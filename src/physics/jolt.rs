//! Minimal Jolt ragdoll backend: measure collider shapes from mesh helpers,
//! spawn one [`JoltRagdoll`](bevy_jolt::JoltRagdoll) spec per character, and
//! sync both directions (bones drive kinematic hitboxes, dynamics drive bones).
//!
//! Three pieces of game-facing API live here: [`CharacterRagdoll`] (flip
//! between hitbox follow and full simulation), [`CharacterColliders`] (bone ↔
//! part mapping), and [`RagdollCollisionLayers`] (Jolt team wiring). Joint
//! limits are fixed anatomical constants in this module. Everything else —
//! mass stabilization, priorities, no-collide, body creation, pose sync —
//! lives in `bevy_jolt`.

use bevy::mesh::VertexAttributeValues;
use bevy::mesh::skinning::SkinnedMesh;
use bevy::platform::collections::{HashMap, HashSet};

use crate::loaders::{CharacterShape, CharacterTemplate};
use bevy::ecs::intern::Internable;
use bevy::math::{Mat3, Quat, Vec3};
use bevy::prelude::*;
use bevy_jolt::{JoltRagdoll, JoltRagdollParts, RagdollJoint, RagdollShape};

use super::{
    COLLIDERS, ColliderBone, DEFAULT_RIG_COLLIDER_BONE_NAMES, HEAD_VERTICES, LEFT_FOOT_VERTICES,
    LEFT_HAND_VERTICES, LOWER_LEFT_ARM_VERTICES, LOWER_LEFT_LEG_VERTICES, LOWER_RIGHT_ARM_VERTICES,
    LOWER_RIGHT_LEG_VERTICES, NECK_VERTICES, PELVIS_VERTICES, PartForCollider, RIGHT_FOOT_VERTICES,
    RIGHT_HAND_VERTICES, TORSO_VERTICES, UPPER_LEFT_ARM_VERTICES, UPPER_LEFT_LEG_VERTICES,
    UPPER_RIGHT_ARM_VERTICES, UPPER_RIGHT_LEG_VERTICES, collider_index, get_collider_parent,
};
use crate::{
    NAME_INTERNER,
    helpers::{RefitCharacter, TeardownCharacter},
    prelude::{
        CharacterRef, CharacterShapeProfile, CharacterSkeleton, SkeletonLodDisabled, SkeletonReady,
    },
    rigs::{RigData, SkeletalBone},
    spawn_skeleton::CharacterScale,
};

/// Jolt team wiring: `membership` picks this character's team, the mask picks
/// which teams it collides with (bit `i` = team `i`).
///
/// NOTE: the layer table is fixed when `JoltPlugin` creates the world, so
/// every team named here must exist in the table the app passes to
/// `JoltPlugin::with_collision_layers`.
#[derive(Component, Clone, Copy, Debug)]
pub struct RagdollCollisionLayers {
    pub membership: u16,
    pub collides_with_mask: u32,
    /// Team parts join while simulated (`CharacterRagdoll::Full`). `None`
    /// (default) keeps parts on `membership` in both modes. Set it when the
    /// follow team must stay quiet (e.g. crowd capsules that skip the
    /// heightmap) but simulated bodies still need the world: the flip moves
    /// every part body across, with no velocity change.
    pub simulated_membership: Option<u16>,
}

impl RagdollCollisionLayers {
    pub const fn new(membership: u16, collides_with_mask: u32) -> Self {
        Self {
            membership,
            collides_with_mask,
            simulated_membership: None,
        }
    }

    /// Team simulated parts collide on; see `simulated_membership`.
    pub const fn with_simulated_membership(mut self, simulated_membership: u16) -> Self {
        self.simulated_membership = Some(simulated_membership);
        self
    }
}

/// Whether ragdoll physics is active: `None` rides the animation as kinematic
/// hitboxes, `Full` simulates every part as dynamic, and `Partial` simulates
/// only the listed bones (the rest stay kinematic and follow their bones).
#[derive(Component, Debug, Clone, PartialEq, Eq, Default)]
pub enum CharacterRagdoll {
    #[default]
    None,
    Full,
    /// Only the listed bones are made dynamic; all others stay kinematic.
    ///
    /// The listed bones may belong to any part of the skeleton, but a
    /// kinematic bone whose parent is dynamic is driven through a hierarchy
    /// that the dynamic parent is rewriting every frame; keep the simulated
    /// set a descendant-closed branch (an arm, a leg) unless the parent is
    /// kinematic too.
    Partial(Vec<ColliderBone>),
}

impl CharacterRagdoll {
    /// Whether the collider for `bone` simulates in this state.
    pub(crate) fn is_dynamic(&self, bone: ColliderBone) -> bool {
        match self {
            CharacterRagdoll::None => false,
            CharacterRagdoll::Full => true,
            CharacterRagdoll::Partial(bones) => bones.contains(&bone),
        }
    }
}

/// Fired from [`set_ragdoll_state`](crate::physics::jolt::set_ragdoll_state)
/// after the native bodies have switched, so observers (e.g. the entry
/// impulse) land on bodies already in their new state.
#[derive(Event, Debug, Clone)]
pub struct RagdollStateChanged {
    pub character: Entity,
    pub state: CharacterRagdoll,
}

/// Bone ↔ baked-part mapping, built at spawn and filled when the spec bakes.
///
/// A character owns one ragdoll spec per connected group of collider bones
/// (one after spawn, more after [`Dismember`]), so the maps below cover every
/// spec's parts at once.
#[derive(Component, Default)]
pub struct CharacterColliders {
    pub bone_entities: HashMap<ColliderBone, Entity>,
    pub collider_entities: HashMap<ColliderBone, Entity>,
    /// Every ragdoll spec this character owns.
    pub ragdoll_entities: Vec<Entity>,
    /// Each collider's offset, shape and joint frame: fixed at spawn, read by
    /// a rebuild so it never has to measure or bake shapes again.
    pub(crate) geometry: ColliderGeometry,
}

impl CharacterColliders {
    pub fn new(_bones_subset: Option<Vec<ColliderBone>>) -> Self {
        Self::default()
    }
}

/// What a rebuild needs to know about each collider.
#[derive(Default, Clone)]
pub(crate) struct ColliderGeometry {
    pub offsets: HashMap<ColliderBone, ColliderOffset>,
    pub shapes: HashMap<ColliderBone, bevy_jolt::RagdollShape>,
    /// The joint bone whose origin anchors this collider's joint (chest at
    /// `spine03`, neck at `neck01`, head at `head`, limbs at their own bone).
    pub anchors: HashMap<ColliderBone, Entity>,
    /// Framed axes for shoulders and ankles, in each side's seated frame.
    pub framed: HashMap<ColliderBone, FramedAxes>,
}

/// A framed joint's cone center and plane reference, carried in local part
/// frames so a rebuild can rotate them to the current pose.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FramedAxes {
    pub center_local: Vec3,
    pub plane_local: Vec3,
}

/// Which collider each baked part of one spec stands for, in spec order.
#[derive(Component, Clone, Debug)]
pub(crate) struct SpecBones(pub Vec<ColliderBone>);

/// Set once a spec's baked parts have been tagged into the owner's map.
#[derive(Component)]
pub(crate) struct SpecTagged;

/// Offset between a collider body and its skeleton joint, both directions.
/// Precomputed once so the per-frame sync never inverts a matrix.
#[derive(Component, Clone, Copy, Debug)]
pub struct ColliderOffset {
    pub collider_to_bone: Transform,
    pub bone_to_collider: Transform,
}

/// Which skeleton bone a collider part follows.
#[derive(Component, Debug, Clone, Copy)]
pub struct BoneForCollider(pub Entity);

/// Which character owns a collider part or ragdoll spec.
#[derive(Component)]
#[relationship(relationship_target = ColliderList)]
pub struct ColliderForCharacter(pub Entity);

/// Auto-maintained list of collider part entities belonging to a character.
#[derive(Component)]
#[relationship_target(relationship = ColliderForCharacter)]
pub struct ColliderList(Vec<Entity>);

#[derive(Component)]
pub(crate) struct NeedsColliders;

/// Pending flip: `CharacterRagdoll` changed but its spec entity did not exist
/// yet, or the spec had no `JoltRagdollHandle` yet. Both are written through
/// `Commands` (the bake observer inserts the handle), so they can only be
/// observed a frame or two after the flip is asked for. This marker persists
/// the intent across frames so the motion/layer change is retried once the
/// bake lands, instead of being dropped with the one-frame `Changed` window.
#[derive(Component)]
pub(crate) struct PendingRagdollApply;

/// Which character owns a ragdoll spec entity (set at spawn, read by the
/// bake tagger).
#[derive(Component, Clone, Copy, Debug)]
pub(crate) struct SpecOwner(pub(crate) Entity);

/// Fixed anatomical joint limits (radians). Hinges (elbows, knees) use
/// `angle_min`/`angle_max`; everything else is a swing-twist cone (`swing`)
/// plus twist range (`twist`).
#[derive(Clone, Copy, Debug)]
struct JointLimit {
    swing: f32,
    twist: f32,
    angle_min: f32,
    angle_max: f32,
}

const fn joint_limit(bone: ColliderBone) -> JointLimit {
    match bone {
        ColliderBone::LowerRightArm | ColliderBone::LowerLeftArm => JointLimit {
            swing: 0.0,
            twist: 0.0,
            angle_min: -0.17,
            angle_max: 2.5,
        },
        ColliderBone::LowerRightLeg | ColliderBone::LowerLeftLeg => JointLimit {
            swing: 0.0,
            twist: 0.0,
            angle_min: -2.4,
            angle_max: 0.0,
        },
        ColliderBone::Chest | ColliderBone::Pelvis => JointLimit {
            swing: 0.5,
            twist: 0.3,
            angle_min: 0.0,
            angle_max: 0.0,
        },
        // The neck and head split the old single head range, so the skull
        // still has the same total travel it had before the neck joint.
        ColliderBone::Neck | ColliderBone::Head => JointLimit {
            swing: 0.25,
            twist: 0.15,
            angle_min: 0.0,
            angle_max: 0.0,
        },
        ColliderBone::UpperRightArm | ColliderBone::UpperLeftArm => JointLimit {
            swing: 1.5,
            twist: 0.5,
            angle_min: 0.0,
            angle_max: 0.0,
        },
        ColliderBone::UpperRightLeg | ColliderBone::UpperLeftLeg => JointLimit {
            swing: 1.22,
            twist: 0.3,
            angle_min: 0.0,
            angle_max: 0.0,
        },
        ColliderBone::LeftHand | ColliderBone::RightHand => JointLimit {
            swing: 0.3,
            twist: 0.3,
            angle_min: 0.0,
            angle_max: 0.0,
        },
        ColliderBone::LeftFoot | ColliderBone::RightFoot => JointLimit {
            swing: 0.2,
            twist: 0.1,
            angle_min: 0.0,
            angle_max: 0.0,
        },
    }
}

/// Which skeleton bone's origin anchors a collider's joint to its parent.
/// A bone's origin sits at its start (the joint that moves it), so for limbs
/// the collider's own bone is the pivot; the chest pivots at `spine03`, the
/// neck at `neck01`, the head at `head`, and the pelvis root has no joint.
/// `None` = no joint.
pub(crate) const fn joint_anchor_bone(bone: ColliderBone) -> Option<&'static str> {
    match bone {
        ColliderBone::Pelvis => None,
        ColliderBone::Chest => Some("spine03"),
        ColliderBone::Neck => Some("neck01"),
        // The head bone's origin is the skull base the skin already pivots
        // around; an anchor below it sweeps the whole head through an arc.
        ColliderBone::Head => Some("head"),
        ColliderBone::UpperRightArm => Some("upperarm01.R"),
        ColliderBone::UpperLeftArm => Some("upperarm01.L"),
        ColliderBone::LowerRightArm => Some("lowerarm01.R"),
        ColliderBone::LowerLeftArm => Some("lowerarm01.L"),
        ColliderBone::RightHand => Some("wrist.R"),
        ColliderBone::LeftHand => Some("wrist.L"),
        ColliderBone::UpperRightLeg => Some("upperleg01.R"),
        ColliderBone::UpperLeftLeg => Some("upperleg01.L"),
        ColliderBone::LowerRightLeg => Some("lowerleg01.R"),
        ColliderBone::LowerLeftLeg => Some("lowerleg01.L"),
        ColliderBone::RightFoot => Some("foot.R"),
        ColliderBone::LeftFoot => Some("foot.L"),
    }
}

/// Limb frames for joints where neither body's long axis is the anatomical
/// axis: the cone opens along an explicit center direction (in world at the
/// bind pose), and the plane axis is a reference direction stripped of any
/// twist-parallel part, so the pair stays orthonormal in each side's seated
/// local frame. Both ankles and shoulders use this: the ankle bisects
/// toes-forward and toes-down, the shoulder points down the arm. Hips keep
/// the default body-Y frame (leg and spine near-parallel, cone already opens
/// down the leg). (`character` prefixes keep the names off the
/// shader-import scan list.)
fn framed_limb_joint_for(
    character_limb: ColliderBone,
    character_anchor: Vec3,
    character_parent_seated: Quat,
    character_child_seated: Quat,
    character_cone_center_world: Vec3,
    character_plane_reference_world: Vec3,
) -> RagdollJoint {
    let limit = joint_limit(character_limb);
    let character_axis_in_frame =
        |character_seated: Quat, character_world_axis: Vec3, character_fallback: Vec3| {
            (character_seated.inverse() * character_world_axis)
                .try_normalize()
                .unwrap_or(character_fallback)
        };
    let character_center_long = character_cone_center_world
        .try_normalize()
        .unwrap_or(Vec3::NEG_Y);
    // Strip the twist-parallel part out of the plane axis in world space
    // (unit vectors there) before carrying it into the seated local frame.
    let character_plane_world = character_plane_reference_world
        - character_center_long * character_plane_reference_world.dot(character_center_long);
    let character_parent_twist =
        character_axis_in_frame(character_parent_seated, character_center_long, Vec3::Y);
    let character_parent_plane =
        character_axis_in_frame(character_parent_seated, character_plane_world, Vec3::X);
    let character_child_twist =
        character_axis_in_frame(character_child_seated, character_center_long, Vec3::Y);
    let character_child_plane =
        character_axis_in_frame(character_child_seated, character_plane_world, Vec3::X);
    RagdollJoint::SwingTwistFramed {
        anchor: character_anchor,
        parent_twist: character_parent_twist,
        parent_plane: character_parent_plane,
        child_twist: character_child_twist,
        child_plane: character_child_plane,
        normal_half_cone: limit.swing,
        plane_half_cone: limit.swing,
        twist_min: -limit.twist,
        twist_max: limit.twist,
    }
}

/// Ankle cone center: bisector of toes-forward and toes-down (`-shin` runs
/// down the leg, the direction the toes point at full plantarflexion). The
/// seated pose still reads zero, but now sits mid-cone instead of at its edge.
fn ankle_cone_center_world(character_foot_world: Vec3, character_shin_world: Vec3) -> Vec3 {
    let character_foot_long = character_foot_world.try_normalize().unwrap_or(Vec3::NEG_Y);
    let character_shin_up = character_shin_world.try_normalize().unwrap_or(Vec3::Y);
    (character_foot_long - character_shin_up)
        .try_normalize()
        .unwrap_or(character_foot_long)
}

/// Toe tip in model space: midpoint of the two foot-helper verts furthest
/// forward (+Z), so the ankle cone aims down the actual foot.
fn foot_toe_model(helpers: &[Vec3], foot_collider: ColliderBone) -> Vec3 {
    let foot_verts = match foot_collider {
        ColliderBone::LeftFoot => LEFT_FOOT_VERTICES,
        ColliderBone::RightFoot => RIGHT_FOOT_VERTICES,
        _ => unreachable!("toe tip only fits feet"),
    };
    let mut first_toe_vert = Vec3::ZERO;
    let mut second_toe_vert = Vec3::ZERO;
    for &helper_index in &foot_verts {
        let helper_position = helpers[helper_index];
        if helper_position.z > first_toe_vert.z {
            second_toe_vert = first_toe_vert;
            first_toe_vert = helper_position;
        } else if helper_position.z > second_toe_vert.z {
            second_toe_vert = helper_position;
        }
    }
    (first_toe_vert + second_toe_vert) * 0.5
}

fn ragdoll_joint_for(bone: ColliderBone, anchor: Vec3) -> RagdollJoint {
    let limit = joint_limit(bone);
    match bone {
        ColliderBone::LowerRightArm
        | ColliderBone::LowerLeftArm
        | ColliderBone::LowerRightLeg
        | ColliderBone::LowerLeftLeg => RagdollJoint::Hinge {
            anchor,
            min: limit.angle_min,
            max: limit.angle_max,
        },
        _ => RagdollJoint::SwingTwist {
            anchor,
            normal_half_cone: limit.swing,
            plane_half_cone: limit.swing,
            twist_min: -limit.twist,
            twist_max: limit.twist,
        },
    }
}

pub(crate) fn mark_needs_colliders(
    mut commands: Commands,
    characters: Query<
        Entity,
        (
            Or<(Added<CharacterColliders>, Added<SkeletonReady>)>,
            With<CharacterColliders>,
            With<SkeletonReady>,
        ),
    >,
) {
    for character_entity in characters.iter() {
        commands.entity(character_entity).insert(NeedsColliders);
    }
}

pub(crate) fn spawn_colliders(
    mut commands: Commands,
    mut characters: Query<
        (
            Entity,
            &CharacterRef,
            &CharacterSkeleton,
            &mut CharacterColliders,
            &GlobalTransform,
            Option<&CharacterScale>,
            Option<&RagdollCollisionLayers>,
        ),
        (With<NeedsColliders>, With<SkeletonReady>),
    >,
    shape_assets: Res<Assets<CharacterShapeProfile>>,
    templates: Res<Assets<CharacterTemplate>>,
    character_shapes: Res<Assets<CharacterShape>>,
    basemesh: Res<crate::basemesh::BaseMesh>,
    rig_data: Res<RigData>,
    container: Option<Res<CharacterPhysicsContainer>>,
) {
    const BATCH_SIZE: usize = 2;
    let mut spawned_character_count = 0;
    // Create the single global container on first use, then reuse it for every
    // character so all ragdoll specs share one world-root parent.
    let container_entity = match container {
        Some(container) => container.0,
        None => {
            let entity = commands
                .spawn((Name::new("CharacterPhysics"), Transform::IDENTITY))
                .id();
            commands.insert_resource(CharacterPhysicsContainer(entity));
            entity
        }
    };
    for (
        character_entity,
        character_shape,
        skeleton,
        mut colliders,
        character_to_world,
        character_scale,
        collision_layers,
    ) in characters.iter_mut()
    {
        if spawned_character_count >= BATCH_SIZE {
            break;
        }

        let Some(shape_asset) = shape_assets.get(&character_shape.0) else {
            continue;
        };
        let Some(blended_helpers) = crate::shape_bake::blend_helpers_for_profile(
            shape_asset,
            &templates,
            &character_shapes,
            &basemesh.vertices,
        ) else {
            continue;
        };
        let helpers = &blended_helpers;

        let Some(rig_spec) = rig_data.0.as_ref() else {
            continue;
        };
        let reference_order = &rig_spec.reference_rig.bone_names;

        // Forward joint→model frames, in reference order. `skeleton` stores
        // the inverses, so invert once here.
        let mut joint_to_model_map: HashMap<&str, Transform> = HashMap::default();
        for (bone_index, &bone_name) in reference_order.iter().enumerate() {
            joint_to_model_map.insert(
                bone_name,
                Transform::from_matrix(skeleton.model_space_inv_bindposes[bone_index].inverse()),
            );
        }

        // Collider-bone → skeleton bone-entity mapping.
        colliders.bone_entities.clear();
        for &collider in &COLLIDERS {
            let joint_name = DEFAULT_RIG_COLLIDER_BONE_NAMES[collider_index(collider)];
            if let Some(&bone_entity) = skeleton
                .bone_map
                .get(NAME_INTERNER.intern(joint_name).leak())
            {
                colliders.bone_entities.insert(collider, bone_entity);
            }
        }

        // Seat under the skeleton root frame (facing fix + rear shift), the
        // same composition the skeleton build uses.
        let rig_name = rig_spec.reference_rig.rig_name.as_str();
        let model_root = Transform::from_rotation(crate::MODEL_ROTATION_FIX).with_translation(
            Vec3::new(0.0, 0.0, crate::rigs::skeleton_rear_offset_meters(rig_name)),
        );
        let character_world = Transform::from(*character_to_world) * model_root;
        let collider_scale = character_scale.map_or(1.0, |scale| scale.0);
        let object_layer = collision_layers.map_or(0, |layers| layers.membership);

        // Measure shapes + offsets at the bind pose, then build the spec.
        // Bodies bake kinematic (hitbox mode): flips only change motion.
        let mut parts: Vec<bevy_jolt::RagdollPart> = Vec::with_capacity(COLLIDERS.len());
        let mut part_order = Vec::with_capacity(COLLIDERS.len());
        let mut geometry = ColliderGeometry::default();
        let mut part_index_of: HashMap<ColliderBone, usize> = HashMap::default();
        for &collider in &COLLIDERS {
            let collider_slot = collider_index(collider);
            let joint_name = DEFAULT_RIG_COLLIDER_BONE_NAMES[collider_slot];
            let Some(&joint_to_model) = joint_to_model_map.get(joint_name) else {
                panic!("collider bone {joint_name} missing from reference rig");
            };
            let (shape, collider_to_model) = collider_shape(collider, helpers, collider_scale);
            let collider_to_joint = Transform::from_matrix(
                joint_to_model.to_matrix().inverse() * collider_to_model.to_matrix(),
            );
            let offset = ColliderOffset {
                collider_to_bone: collider_to_joint,
                bone_to_collider: Transform::from_matrix(collider_to_joint.to_matrix().inverse()),
            };
            // Seat at the bind pose: spawn runs before first animation, so
            // model-space placement is exact with no bone reads.
            let part_world = character_world * collider_to_model;
            // Anchor at the mapped bone's origin (bind pose): limbs pivot at
            // their own bone start, chest at spine03, neck at neck01, head at
            // the head bone. Pelvis has no joint; its anchor is unused but
            // kept at its center.
            let anchor = joint_anchor_bone(collider)
                .and_then(|anchor_bone| joint_to_model_map.get(anchor_bone))
                .map(|anchor_to_model| (character_world * *anchor_to_model).translation)
                .unwrap_or(part_world.translation);
            // The anchor bone entity, for a runtime rebuild that reads the
            // live joint pose instead of the bind-pose frame.
            if let Some(anchor_bone) = joint_anchor_bone(collider)
                && let Some(&anchor_entity) = skeleton
                    .bone_map
                    .get(NAME_INTERNER.intern(anchor_bone).leak())
            {
                geometry.anchors.insert(collider, anchor_entity);
            }
            let parent_part = get_collider_parent(collider)
                .and_then(|parent| part_index_of.get(&parent).copied());
            part_index_of.insert(collider, parts.len());
            part_order.push(collider);
            // Framed joints aim the cone along the anatomical axis instead of
            // body-local Y: ankles bisect toes-forward/toes-down, shoulders
            // point down the arm (laterally outward, not down like the hips).
            // The axes are stored in each side's local frame so a rebuild can
            // carry them through a different pose.
            let character_parent_seated = parent_part
                .and_then(|character_parent_index| parts.get(character_parent_index))
                .map(|character_parent_part| character_parent_part.part_rotation)
                .unwrap_or(character_world.rotation);
            let (joint, framed) = match collider {
                ColliderBone::LeftFoot | ColliderBone::RightFoot => {
                    let character_foot_world = character_world.rotation
                        * (foot_toe_model(helpers, collider) - joint_to_model.translation);
                    let character_shin_world = parent_part
                        .and_then(|character_parent_index| parts.get(character_parent_index))
                        .map(|character_parent_part| character_parent_part.part_rotation * Vec3::Y)
                        .unwrap_or(character_world.rotation * Vec3::Y);
                    let center_world = ankle_cone_center_world(character_foot_world, character_shin_world);
                    let framed = FramedAxes {
                        center_local: part_world.rotation.inverse() * center_world,
                        plane_local: character_parent_seated.inverse() * character_shin_world,
                    };
                    (
                        framed_limb_joint_for(
                            collider,
                            anchor,
                            character_parent_seated,
                            part_world.rotation,
                            center_world,
                            character_shin_world,
                        ),
                        Some(framed),
                    )
                }
                ColliderBone::UpperLeftArm | ColliderBone::UpperRightArm => {
                    // Straight out sideways in world: down the arm with the
                    // vertical stripped out, so the cone opens horizontally
                    // (arms rest ~37° off vertical at the bind pose, but the
                    // socket's mid-range points laterally outward).
                    let character_arm_world = part_world.rotation * Vec3::Y;
                    let character_outward_world = (character_arm_world
                        - Vec3::Y * character_arm_world.dot(Vec3::Y))
                    .try_normalize()
                    .unwrap_or(character_arm_world);
                    let plane_world = character_world.rotation * Vec3::Y;
                    let framed = FramedAxes {
                        center_local: part_world.rotation.inverse() * character_outward_world,
                        plane_local: character_parent_seated.inverse() * plane_world,
                    };
                    (
                        framed_limb_joint_for(
                            collider,
                            anchor,
                            character_parent_seated,
                            part_world.rotation,
                            character_outward_world,
                            plane_world,
                        ),
                        Some(framed),
                    )
                }
                _ => (ragdoll_joint_for(collider, anchor), None),
            };
            if let Some(framed) = framed {
                geometry.framed.insert(collider, framed);
            }
            geometry.offsets.insert(collider, offset);
            geometry.shapes.insert(collider, shape);
            parts.push(bevy_jolt::RagdollPart {
                shape,
                part_position: part_world.translation,
                part_rotation: part_world.rotation,
                parent_part,
                joint,
            });
        }
        let spec_bones = SpecBones(part_order.clone());
        let spec_id = commands
            .spawn((
                Name::new("RagdollSpec"),
                JoltRagdoll {
                    parts,
                    object_layer,
                    density_kg_per_m3: 1000.0,
                    motion: bevy_jolt::JoltMotion::Kinematic,
                },
                ColliderForCharacter(character_entity),
                SpecOwner(character_entity),
                spec_bones,
            ))
            .id();
        commands.entity(container_entity).add_child(spec_id);
        colliders.ragdoll_entities.push(spec_id);
        colliders.geometry = geometry;
        // Apply the character's current state to the freshly baked bodies
        // once their handles land (covers a state set before the spec existed).
        commands.entity(character_entity).insert(PendingRagdollApply);
        commands.entity(character_entity).remove::<NeedsColliders>();
        spawned_character_count += 1;
    }
}

/// Applies [`CharacterRagdoll`] to the bodies: `Full` simulates every part,
/// `Partial` simulates only its bones, `None` rides the bones as kinematic
/// hitboxes. Bodies are flipped one at a time because one character may own
/// several specs after a [`Dismember`].
///
/// A flip is asked for once but cannot always be answered immediately: the
/// spec entities and their `JoltRagdollHandle`s are written through
/// `Commands`, so neither is visible until the next flush, and the baked parts
/// are tagged a frame after that. The query therefore also matches characters
/// carrying [`PendingRagdollApply`] so the flip survives until every spec is
/// ready.
pub(crate) fn set_ragdoll_state(
    characters: Query<
        (
            Entity,
            &CharacterRagdoll,
            &CharacterColliders,
            Option<&RagdollCollisionLayers>,
        ),
        Or<(Changed<CharacterRagdoll>, With<PendingRagdollApply>)>,
    >,
    handles: Query<&bevy_jolt::JoltRagdollHandle>,
    ragdoll_parts: Query<&bevy_jolt::JoltRagdollParts>,
    parts: Query<(&ColliderBone, &Transform)>,
    mut commands: Commands,
    mut physics_world: ResMut<bevy_jolt::JoltPhysicsWorld>,
) {
    for (character_entity, ragdoll, colliders, collision_layers) in characters.iter() {
        if colliders.ragdoll_entities.is_empty() {
            commands
                .entity(character_entity)
                .insert(PendingRagdollApply);
            continue; // Transient: colliders still spawning.
        }
        let follow_team = collision_layers.map_or(0, |layers| layers.membership);
        let simulated_team = collision_layers
            .and_then(|layers| layers.simulated_membership)
            .unwrap_or(follow_team);
        let mut ready = true;
        let world = &mut *physics_world;
        for &spec_entity in &colliders.ragdoll_entities {
            let Ok(handle) = handles.get(spec_entity) else {
                ready = false;
                continue; // Transient: bake observer hasn't run yet.
            };
            let Ok(baked) = ragdoll_parts.get(spec_entity) else {
                ready = false;
                continue; // Transient: spec not baked yet.
            };
            let mut spec_simulates = false;
            for (part_index, &part_entity) in baked.part_entities.iter().enumerate() {
                let Ok((&bone, part_transform)) = parts.get(part_entity) else {
                    ready = false;
                    continue; // Transient: parts not tagged yet.
                };
                let dynamic = ragdoll.is_dynamic(bone);
                spec_simulates |= dynamic;
                let Some(&body_id) = baked.body_ids.get(part_index) else {
                    ready = false;
                    continue;
                };
                world.set_body_motion(
                    body_id,
                    if dynamic {
                        bevy_jolt::JoltMotion::Dynamic
                    } else {
                        bevy_jolt::JoltMotion::Kinematic
                    },
                );
                if dynamic {
                    // A dynamic body ignores a target, and a stale one would
                    // keep teleporting it back toward the bone.
                    commands
                        .entity(part_entity)
                        .remove::<bevy_jolt::JoltKinematicTarget>();
                } else {
                    commands.entity(part_entity).insert(
                        bevy_jolt::JoltKinematicTarget {
                            target_position: part_transform.translation,
                            target_rotation: part_transform.rotation,
                        },
                    );
                }
            }
            world.ragdoll_set_layer(
                handle.id(),
                if spec_simulates {
                    simulated_team
                } else {
                    follow_team
                },
            );
        }
        if !ready {
            commands
                .entity(character_entity)
                .insert(PendingRagdollApply);
            continue; // Transient: retry once the bake and tags land.
        }
        // Drop the pending marker before the trigger so a character that
        // matched this frame via `Changed` cannot have `RagdollStateChanged`
        // fire twice.
        commands
            .entity(character_entity)
            .remove::<PendingRagdollApply>();
        commands.trigger(RagdollStateChanged {
            character: character_entity,
            state: ragdoll.clone(),
        });
    }
}

/// Drives kinematic ragdoll parts toward their bones every tick (hitbox
/// mode). Jolt derives velocity from the delta, so followers shove dynamics
/// aside. Dynamic parts (ragdoll mode) are skipped. Runs in `FixedUpdate`,
/// before the step.
pub(crate) fn sync_colliders(
    characters: Query<(&CharacterRagdoll, &CharacterColliders)>,
    bones: Query<&GlobalTransform, Allow<SkeletonLodDisabled>>,
    mut parts: Query<(
        &mut Transform,
        &mut bevy_jolt::JoltKinematicTarget,
        &ColliderOffset,
        &BoneForCollider,
        &ColliderForCharacter,
    )>,
) {
    for (ragdoll, colliders) in characters.iter() {
        if matches!(ragdoll, CharacterRagdoll::Full) {
            continue;
        }
        for (&bone_type, &part_entity) in colliders.collider_entities.iter() {
            if ragdoll.is_dynamic(bone_type) {
                continue;
            }
            let Ok((mut part_transform, mut target, offset, bone_link, _)) =
                parts.get_mut(part_entity)
            else {
                continue; // Transient: tagger hasn't run, or no target yet.
            };
            let Ok(joint_to_world) = bones.get(bone_link.0) else {
                continue; // Transient: bone gone before its part despawns.
            };
            let target_world = Transform::from(*joint_to_world) * offset.collider_to_bone;
            part_transform.translation = target_world.translation;
            part_transform.rotation = target_world.rotation;
            if target.target_position != target_world.translation
                || target.target_rotation != target_world.rotation
            {
                target.target_position = target_world.translation;
                target.target_rotation = target_world.rotation;
            }
        }
    }
}

/// Ensures every ragdoll part carries a `JoltKinematicTarget`. Runs after
/// `sync_colliders`; separate query because that system only matches
/// entities that already have the component.
pub(crate) fn ensure_kinematic_targets(
    characters: Query<(&CharacterRagdoll, &CharacterColliders)>,
    tagged: Query<
        (Entity, &Transform),
        (With<ColliderBone>, Without<bevy_jolt::JoltKinematicTarget>),
    >,
    mut commands: Commands,
) {
    for (ragdoll, colliders) in characters.iter() {
        if matches!(ragdoll, CharacterRagdoll::Full) {
            continue;
        }
        for (&bone_type, &part_entity) in colliders.collider_entities.iter() {
            if ragdoll.is_dynamic(bone_type) {
                continue;
            }
            if let Ok((_, part_transform)) = tagged.get(part_entity) {
                commands
                    .entity(part_entity)
                    .insert(bevy_jolt::JoltKinematicTarget {
                        target_position: part_transform.translation,
                        target_rotation: part_transform.rotation,
                    });
            }
        }
    }
}

/// Ask for the listed collider bones to be cut away from the rest of the
/// character's ragdoll.
///
/// The character's current groups are split at every parent-child boundary
/// that crosses the named set, then the specs are torn down and respawned one
/// per connected group, seated from the current joint pose; a group whose root
/// collider's parent is outside it gets no parent joint. Cuts accumulate: a
/// second call splits the group holding the new bones without reconnecting the
/// groups an earlier call made.
///
/// Every mesh part carrying [`PartForCollider`] has its vertex weights moved
/// onto its own group's bones, so a piece follows its group and leaves nothing
/// behind on the cut face. The mesh is replaced with a corrected copy and the
/// `SkinnedMesh` and joint entities stay: the piece keeps the same skeleton.
///
/// A character in [`CharacterRagdoll::None`] is promoted to
/// [`CharacterRagdoll::Partial`] over the severed bones, so the pieces
/// simulate while the rest stays kinematic. `Full` and `Partial` keep their
/// state; a `Partial` list gains the severed bones so they do not stay limp.
#[derive(Event, Debug, Clone)]
pub struct Dismember {
    pub character: Entity,
    pub bones: Vec<ColliderBone>,
}

pub(crate) fn on_dismember(
    trigger: On<Dismember>,
    mut commands: Commands,
    mut characters: Query<(
        &mut CharacterRagdoll,
        &mut CharacterColliders,
        Option<&RagdollCollisionLayers>,
    )>,
    bone_transforms: Query<&GlobalTransform>,
    spec_bones: Query<&SpecBones>,
    parents: Query<&ChildOf>,
    parts: Query<(Entity, &PartForCollider, Option<&SkinnedMesh>, Option<&Mesh3d>)>,
    mut meshes: ResMut<Assets<Mesh>>,
    container: Option<Res<CharacterPhysicsContainer>>,
) {
    let Dismember { character, bones } = trigger.event();
    if bones.is_empty() {
        return;
    }
    let Ok((mut ragdoll, mut colliders, layers)) = characters.get_mut(*character) else {
        return; // The event names something that is not a collided character.
    };
    if colliders.geometry.offsets.len() != COLLIDERS.len() {
        return; // Colliders have not spawned yet; there is nothing to cut.
    }
    let container_entity = match container {
        Some(container) => container.0,
        None => {
            let entity = commands
                .spawn((Name::new("CharacterPhysics"), Transform::IDENTITY))
                .id();
            commands.insert_resource(CharacterPhysicsContainer(entity));
            entity
        }
    };

    let severed: HashSet<ColliderBone> = bones.iter().copied().collect();
    let mut current: Vec<Vec<ColliderBone>> = colliders
        .ragdoll_entities
        .iter()
        .filter_map(|&spec_entity| {
            spec_bones
                .get(spec_entity)
                .ok()
                .map(|spec| spec.0.clone())
        })
        .collect();
    if current.is_empty() {
        current.push(COLLIDERS.to_vec());
    }
    let groups = split_current_groups(&current, &severed);
    if groups == current {
        return; // These bones are already on their own side of a cut.
    }
    reweight_parts(
        *character,
        &groups,
        &colliders,
        &parents,
        &parts,
        &mut meshes,
        &mut commands,
    );

    let grouped_parts: Vec<(Vec<ColliderBone>, Vec<bevy_jolt::RagdollPart>)> = groups
        .into_iter()
        .map(|group| {
            let parts = build_group_parts(
                &group,
                &colliders.geometry,
                &colliders.bone_entities,
                &bone_transforms,
            );
            (group, parts)
        })
        .collect();

    // Jolt cannot remove a part or a joint from a baked ragdoll, so the whole
    // set is rebuilt; the bodies come back at the pose on screen.
    for spec_entity in colliders.ragdoll_entities.drain(..) {
        commands.entity(spec_entity).despawn();
    }
    colliders.collider_entities.clear();
    let object_layer = layers.map_or(0, |layers| layers.membership);
    for (group, parts) in grouped_parts {
        let spec_entity = commands
            .spawn((
                Name::new("RagdollSpec"),
                JoltRagdoll {
                    parts,
                    object_layer,
                    density_kg_per_m3: 1000.0,
                    motion: bevy_jolt::JoltMotion::Kinematic,
                },
                ColliderForCharacter(*character),
                SpecOwner(*character),
                SpecBones(group),
            ))
            .id();
        commands.entity(container_entity).add_child(spec_entity);
        colliders.ragdoll_entities.push(spec_entity);
    }

    let next_state = match &*ragdoll {
        CharacterRagdoll::None => CharacterRagdoll::Partial(bones.clone()),
        CharacterRagdoll::Partial(existing) => {
            let mut dynamic = existing.clone();
            for bone in bones {
                if !dynamic.contains(bone) {
                    dynamic.push(*bone);
                }
            }
            CharacterRagdoll::Partial(dynamic)
        }
        CharacterRagdoll::Full => CharacterRagdoll::Full,
    };
    *ragdoll = next_state;
    commands.entity(*character).insert(PendingRagdollApply);
}

/// Splits only the groups that contain a severed bone. `COLLIDERS` is
/// parents-first, so a bone whose parent stays on its side joins that parent's
/// piece and every other bone starts one. A group without a severed bone passes
/// through unchanged, which keeps earlier cuts separate.
fn split_current_groups(
    current: &[Vec<ColliderBone>],
    severed: &HashSet<ColliderBone>,
) -> Vec<Vec<ColliderBone>> {
    let mut result: Vec<Vec<ColliderBone>> = Vec::new();
    for group in current {
        if !group.iter().any(|bone| severed.contains(bone)) {
            result.push(group.clone());
            continue;
        }
        let members: HashSet<ColliderBone> = group.iter().copied().collect();
        let mut pieces: Vec<Vec<ColliderBone>> = Vec::new();
        let mut piece_of: HashMap<ColliderBone, usize> = HashMap::default();
        for &bone in &COLLIDERS {
            if !members.contains(&bone) {
                continue;
            }
            let same_side_parent = get_collider_parent(bone)
                .filter(|parent| {
                    members.contains(parent)
                        && severed.contains(parent) == severed.contains(&bone)
                })
                .and_then(|parent| piece_of.get(&parent).copied());
            match same_side_parent {
                Some(piece) => {
                    pieces[piece].push(bone);
                    piece_of.insert(bone, piece);
                }
                None => {
                    piece_of.insert(bone, pieces.len());
                    pieces.push(vec![bone]);
                }
            }
        }
        result.extend(pieces);
    }
    result
}

/// Moves every vertex weight that sits on a bone of another group onto the
/// part's own collider bone, so a part follows its group and the two sides of a
/// cut do not drag each other's vertices. A corrected mesh is added only for a
/// part that actually crosses a group boundary; the original stays for
/// everything else and the `SkinnedMesh` is reused.
fn reweight_parts(
    character: Entity,
    groups: &[Vec<ColliderBone>],
    colliders: &CharacterColliders,
    parents: &Query<&ChildOf>,
    parts: &Query<(Entity, &PartForCollider, Option<&SkinnedMesh>, Option<&Mesh3d>)>,
    meshes: &mut Assets<Mesh>,
    commands: &mut Commands,
) {
    let mut collider_of_entity: HashMap<Entity, ColliderBone> = HashMap::default();
    for (&bone, &entity) in &colliders.bone_entities {
        collider_of_entity.insert(entity, bone);
    }
    let mut group_of_collider: HashMap<ColliderBone, usize> = HashMap::default();
    for (group_index, group) in groups.iter().enumerate() {
        for &bone in group {
            group_of_collider.insert(bone, group_index);
        }
    }
    // The group a joint belongs to is the one of its nearest collider ancestor;
    // the root collider is "root", so every skeleton bone resolves.
    let group_of_joint = |joint: Entity| -> Option<usize> {
        let mut current = joint;
        loop {
            if let Some(&collider) = collider_of_entity.get(&current) {
                return group_of_collider.get(&collider).copied();
            }
            match parents.get(current) {
                Ok(parent) => current = parent.parent(),
                Err(_) => return None,
            }
        }
    };

    for (part_entity, part_bone, skinned, mesh3d) in parts.iter() {
        if !parents
            .iter_ancestors::<ChildOf>(part_entity)
            .any(|ancestor| ancestor == character)
        {
            continue; // Another character's part.
        }
        let (Some(skinned), Some(mesh3d)) = (skinned, mesh3d) else {
            continue; // Transient: skinning or the mesh has not landed.
        };
        let Some(&part_group) = group_of_collider.get(&part_bone.0) else {
            continue;
        };
        let Some(&part_bone_entity) = colliders.bone_entities.get(&part_bone.0) else {
            continue;
        };
        let Some(part_bone_index) =
            skinned.joints.iter().position(|&joint| joint == part_bone_entity)
        else {
            continue;
        };
        let joint_groups: Vec<Option<usize>> = skinned
            .joints
            .iter()
            .map(|&joint| group_of_joint(joint))
            .collect();
        let Some(source) = meshes.get(&mesh3d.0) else {
            continue; // Transient: mesh still loading.
        };
        let (
            Some(VertexAttributeValues::Uint16x4(indices)),
            Some(VertexAttributeValues::Float32x4(weights)),
        ) = (
            source.attribute(Mesh::ATTRIBUTE_JOINT_INDEX),
            source.attribute(Mesh::ATTRIBUTE_JOINT_WEIGHT),
        )
        else {
            continue; // Not a skinned mesh.
        };
        let mut new_indices = indices.clone();
        let mut new_weights = weights.clone();
        let mut changed = false;
        for vertex in 0..new_indices.len() {
            let mut slots: [(u16, f32); 4] = [
                (new_indices[vertex][0], new_weights[vertex][0]),
                (new_indices[vertex][1], new_weights[vertex][1]),
                (new_indices[vertex][2], new_weights[vertex][2]),
                (new_indices[vertex][3], new_weights[vertex][3]),
            ];
            let mut moved = 0.0;
            for slot in &mut slots {
                if slot.1 <= 0.0 {
                    continue;
                }
                let in_group = joint_groups
                    .get(slot.0 as usize)
                    .copied()
                    .flatten()
                    == Some(part_group);
                if !in_group {
                    moved += slot.1;
                    slot.1 = 0.0;
                }
            }
            if moved <= 0.0 {
                continue;
            }
            changed = true;
            match slots
                .iter()
                .position(|&(joint, _)| joint as usize == part_bone_index)
            {
                Some(slot) => slots[slot].1 += moved,
                None => {
                    let slot = (0..slots.len())
                        .min_by(|&a, &b| slots[a].1.total_cmp(&slots[b].1))
                        .expect("four influence slots");
                    slots[slot] = (part_bone_index as u16, moved);
                }
            }
            let total: f32 = slots.iter().map(|&(_, weight)| weight).sum();
            if total > 0.0 {
                for slot in &mut slots {
                    slot.1 /= total;
                }
            }
            new_indices[vertex] = [slots[0].0, slots[1].0, slots[2].0, slots[3].0];
            new_weights[vertex] = [slots[0].1, slots[1].1, slots[2].1, slots[3].1];
        }
        if changed {
            let mut edited = source.clone();
            edited.insert_attribute(
                Mesh::ATTRIBUTE_JOINT_INDEX,
                VertexAttributeValues::Uint16x4(new_indices),
            );
            edited.insert_attribute(
                Mesh::ATTRIBUTE_JOINT_WEIGHT,
                VertexAttributeValues::Float32x4(new_weights),
            );
            commands.entity(part_entity).insert(Mesh3d(meshes.add(edited)));
        }
    }
}

/// Builds one spec's parts from the current joint pose, reading the shape and
/// offset stored at collider spawn so no shape bake runs again.
fn build_group_parts(
    group: &[ColliderBone],
    geometry: &ColliderGeometry,
    bone_entities: &HashMap<ColliderBone, Entity>,
    bone_transforms: &Query<&GlobalTransform>,
) -> Vec<bevy_jolt::RagdollPart> {
    let mut parts: Vec<bevy_jolt::RagdollPart> = Vec::with_capacity(group.len());
    let mut index_of: HashMap<ColliderBone, usize> = HashMap::default();
    for &bone in group {
        let Some(&offset) = geometry.offsets.get(&bone) else {
            panic!("{bone:?} has no stored collider offset: its colliders never spawned");
        };
        let Some(&shape) = geometry.shapes.get(&bone) else {
            panic!("{bone:?} has no stored collider shape: its colliders never spawned");
        };
        let Some(&bone_entity) = bone_entities.get(&bone) else {
            continue; // This character's skeleton lacks the collider's joint.
        };
        let Ok(bone_to_world) = bone_transforms.get(bone_entity) else {
            continue; // Skeleton torn down before the rebuild ran.
        };
        let part_world = Transform::from(*bone_to_world) * offset.collider_to_bone;
        let parent_part =
            get_collider_parent(bone).and_then(|parent| index_of.get(&parent).copied());
        let anchor = geometry
            .anchors
            .get(&bone)
            .and_then(|anchor_entity| bone_transforms.get(*anchor_entity).ok())
            .map(|anchor_to_world| anchor_to_world.translation())
            .unwrap_or(part_world.translation);
        let parent_rotation = parent_part
            .map(|parent_index| parts[parent_index].part_rotation)
            .unwrap_or(part_world.rotation);
        let joint = if parent_part.is_some() {
            match geometry.framed.get(&bone) {
                Some(frame) => framed_limb_joint_for(
                    bone,
                    anchor,
                    parent_rotation,
                    part_world.rotation,
                    part_world.rotation * frame.center_local,
                    parent_rotation * frame.plane_local,
                ),
                None => ragdoll_joint_for(bone, anchor),
            }
        } else {
            ragdoll_joint_for(bone, part_world.translation)
        };
        index_of.insert(bone, parts.len());
        parts.push(bevy_jolt::RagdollPart {
            shape,
            part_position: part_world.translation,
            part_rotation: part_world.rotation,
            parent_part,
            joint,
        });
    }
    parts
}

/// Tags baked ragdoll parts with their collider mapping once `bevy_jolt`
/// expands a spec: `ColliderBone` + the stored `ColliderOffset` +
/// `BoneForCollider`, and files every part into the owner's map. Works per
/// spec so a character can own several after a [`Dismember`].
pub(crate) fn tag_ragdoll_parts(
    mut commands: Commands,
    specs: Query<
        (
            Entity,
            &SpecOwner,
            &SpecBones,
            &JoltRagdollParts,
        ),
        Without<SpecTagged>,
    >,
    mut characters: Query<&mut CharacterColliders>,
) {
    for (spec_entity, owner, bones, baked) in specs.iter() {
        let Ok(mut colliders) = characters.get_mut(owner.0) else {
            continue; // Transient: character torn down before bake flushed.
        };
        if !colliders.ragdoll_entities.contains(&spec_entity) {
            // A rebuild replaced this spec before its bake was tagged. Its
            // parts are about to be despawned and must not enter the fresh map.
            commands.entity(spec_entity).insert(SpecTagged);
            continue;
        }
        for (part_index, part_entity) in baked.part_entities.iter().enumerate() {
            let Some(&bone) = bones.0.get(part_index) else {
                continue;
            };
            let Some(&offset) = colliders.geometry.offsets.get(&bone) else {
                continue;
            };
            commands
                .entity(*part_entity)
                .insert((bone, offset, ColliderForCharacter(owner.0)));
            if let Some(&bone_entity) = colliders.bone_entities.get(&bone) {
                commands
                    .entity(*part_entity)
                    .insert(BoneForCollider(bone_entity));
            }
            colliders.collider_entities.insert(bone, *part_entity);
        }
        commands.entity(spec_entity).insert(SpecTagged);
    }
}

pub(crate) fn sync_bones_to_ragdoll(
    mut characters: Query<(&CharacterRagdoll, &mut CharacterColliders)>,
    colliders: Query<(&Transform, &ColliderOffset), (With<ColliderBone>, Without<SkeletalBone>)>,
    mut bones: Query<
        (&mut Transform, Option<&ChildOf>),
        (
            With<SkeletalBone>,
            Without<ColliderBone>,
            Allow<SkeletonLodDisabled>,
        ),
    >,
    global_transforms: Query<&GlobalTransform, Allow<SkeletonLodDisabled>>,
) {
    for (ragdoll, character_colliders) in characters.iter_mut() {
        if matches!(ragdoll, CharacterRagdoll::None) {
            continue;
        }
        for &bone_type in COLLIDERS.iter() {
            let Some(&collider_entity) = character_colliders.collider_entities.get(&bone_type)
            else {
                continue;
            };
            let Ok((collider_transform, offset)) = colliders.get(collider_entity) else {
                continue;
            };
            let joint_to_world = *collider_transform * offset.bone_to_collider;
            let Some(&bone_entity) = character_colliders.bone_entities.get(&bone_type) else {
                continue;
            };
            let local = {
                let (_, parent) = bones.get(bone_entity).expect("bone entity should be valid");
                if let Some(parent) = parent {
                    let parent_entity = parent.parent();
                    if let Ok(parent_to_world) = global_transforms.get(parent_entity) {
                        Transform::from_matrix(parent_to_world.to_matrix().inverse())
                            * joint_to_world
                    } else {
                        joint_to_world
                    }
                } else {
                    joint_to_world
                }
            };
            if let Ok((mut transform, _)) = bones.get_mut(bone_entity) {
                let position_delta = (local.translation - transform.translation).length();
                let rotation_delta = local.rotation.angle_between(transform.rotation);
                if position_delta > 0.0001 || rotation_delta > 0.0001 {
                    const LERP_FACTOR: f32 = 0.85;
                    transform.translation =
                        transform.translation.lerp(local.translation, LERP_FACTOR);
                    transform.rotation = transform.rotation.slerp(local.rotation, LERP_FACTOR);
                }
            }
        }
    }
}

/// Single global, static (identity, world-root) entity holding all
/// characters' ragdoll spec entities. Plain identity: no physics.
#[derive(Resource)]
pub struct CharacterPhysicsContainer(pub Entity);

fn collider_shape(
    collider: ColliderBone,
    helpers: &[Vec3],
    scale: f32,
) -> (RagdollShape, Transform) {
    match collider {
        ColliderBone::Head => head_shape(helpers, scale),
        ColliderBone::Neck => neck_shape(helpers, scale),
        ColliderBone::Chest | ColliderBone::Pelvis => midsection_shape(helpers, collider, scale),
        ColliderBone::UpperRightArm
        | ColliderBone::UpperLeftArm
        | ColliderBone::LowerRightArm
        | ColliderBone::LowerLeftArm
        | ColliderBone::UpperRightLeg
        | ColliderBone::UpperLeftLeg
        | ColliderBone::LowerRightLeg
        | ColliderBone::LowerLeftLeg => limb_shape(helpers, collider, scale),
        ColliderBone::LeftHand
        | ColliderBone::RightHand
        | ColliderBone::LeftFoot
        | ColliderBone::RightFoot => extremity_shape(helpers, collider, scale),
    }
}

fn head_shape(helpers: &[Vec3], scale: f32) -> (RagdollShape, Transform) {
    let head_center = (helpers[HEAD_VERTICES[0]] + helpers[HEAD_VERTICES[1]]) * 0.5;
    let head_radius = (helpers[HEAD_VERTICES[0]] - head_center).length() * scale;
    // Sphere needs no orientation, but the joint frame does: identity keeps
    // local Y up the spine so the head cone opens along the neck.
    (
        RagdollShape::Sphere {
            radius: head_radius,
        },
        Transform::from_translation(head_center),
    )
}

/// Throat-to-nape sphere: the two helper verts are the front and back of the
/// neck column, so their midpoint is the column's centre and half their
/// separation is its radius. It fills the gap the chest box and head sphere
/// leave, which is what lets the neck body take half the head's rotation
/// instead of the skin collapsing across one joint.
fn neck_shape(helpers: &[Vec3], scale: f32) -> (RagdollShape, Transform) {
    let neck_center = (helpers[NECK_VERTICES[0]] + helpers[NECK_VERTICES[1]]) * 0.5;
    let neck_radius = (helpers[NECK_VERTICES[0]] - neck_center).length() * scale;
    (
        RagdollShape::Sphere {
            radius: neck_radius,
        },
        Transform::from_translation(neck_center),
    )
}

fn midsection_shape(
    helpers: &[Vec3],
    joint: ColliderBone,
    scale: f32,
) -> (RagdollShape, Transform) {
    let ref_verts = match joint {
        ColliderBone::Chest => TORSO_VERTICES,
        ColliderBone::Pelvis => PELVIS_VERTICES,
        _ => unreachable!("midsection shape only fits chest and pelvis"),
    };

    let mut verts = [Vec3::ZERO; 8];
    for (vert_index, mesh_vert) in ref_verts.iter().enumerate() {
        verts[vert_index] = helpers[*mesh_vert];
        verts[vert_index + 4] = Vec3::new(
            -verts[vert_index].x,
            verts[vert_index].y,
            verts[vert_index].z,
        );
    }
    let center = verts.iter().sum::<Vec3>() / 8.;

    let xmin = verts.iter().map(|vert| vert.x).reduce(f32::min).unwrap();
    let xmax = verts.iter().map(|vert| vert.x).reduce(f32::max).unwrap();
    let ymin = verts.iter().map(|vert| vert.y).reduce(f32::min).unwrap();
    let ymax = verts.iter().map(|vert| vert.y).reduce(f32::max).unwrap();
    let zmin = verts.iter().map(|vert| vert.z).reduce(f32::min).unwrap();
    let zmax = verts.iter().map(|vert| vert.z).reduce(f32::max).unwrap();

    // Spine-aligned frame: local Y runs up the spine toward the next collider
    // in the chain (pelvis -> chest -> head), matching how limbs build Y
    // along the limb. Identity rotation in model space, so the measured
    // extents map straight onto local axes with no swaps or flips. This also
    // fixes the joint frames: the bake derives twist (local Y) from these
    // seated rotations, so chest/head cones now open along the spine.
    (
        RagdollShape::Box {
            half_extents: Vec3::new(
                (xmax - xmin) * scale * 0.5,
                (ymax - ymin) * scale * 0.5,
                (zmax - zmin) * scale * 0.5,
            ),
        },
        Transform::from_translation(center),
    )
}

fn limb_shape(helpers: &[Vec3], joint: ColliderBone, scale: f32) -> (RagdollShape, Transform) {
    let ref_verts = match joint {
        ColliderBone::LowerLeftArm => LOWER_LEFT_ARM_VERTICES,
        ColliderBone::LowerRightArm => LOWER_RIGHT_ARM_VERTICES,
        ColliderBone::UpperLeftArm => UPPER_LEFT_ARM_VERTICES,
        ColliderBone::UpperRightArm => UPPER_RIGHT_ARM_VERTICES,
        ColliderBone::LowerLeftLeg => LOWER_LEFT_LEG_VERTICES,
        ColliderBone::LowerRightLeg => LOWER_RIGHT_LEG_VERTICES,
        ColliderBone::UpperLeftLeg => UPPER_LEFT_LEG_VERTICES,
        ColliderBone::UpperRightLeg => UPPER_RIGHT_LEG_VERTICES,
        _ => unreachable!("limb shape only fits arms and legs"),
    };
    let verts: Vec<Vec3> = ref_verts.iter().map(|&vert| helpers[vert]).collect();

    let segment_start = (verts[0] + verts[1]) * 0.5;
    let segment_end = (verts[2] + verts[3]) * 0.5;
    let radius = (verts[0] - verts[1]).length() * 0.5 * scale;
    let center = (segment_start + segment_end) * 0.5;
    let limb_direction = (segment_start - segment_end).normalize();
    let limb_side = limb_direction.cross(Vec3::NEG_Z).normalize();
    let limb_forward = limb_direction.cross(limb_side);

    (
        RagdollShape::Capsule {
            cylinder_half_height: (segment_start - segment_end).length() * scale * 0.5,
            radius,
        },
        Transform::from_translation(center).with_rotation(Quat::from_mat3(&Mat3::from_cols(
            limb_forward,
            limb_direction,
            limb_side,
        ))),
    )
}

fn extremity_shape(helpers: &[Vec3], joint: ColliderBone, scale: f32) -> (RagdollShape, Transform) {
    let ref_verts = match joint {
        ColliderBone::LeftHand => LEFT_HAND_VERTICES,
        ColliderBone::RightHand => RIGHT_HAND_VERTICES,
        ColliderBone::LeftFoot => LEFT_FOOT_VERTICES,
        ColliderBone::RightFoot => RIGHT_FOOT_VERTICES,
        _ => unreachable!("extremity shape only fits hands and feet"),
    };
    let verts: Vec<Vec3> = ref_verts.iter().map(|&vert| helpers[vert]).collect();

    let x = (verts[0] - verts[1]).length() * scale;
    let y = (verts[2] - verts[3]).length() * scale;
    let z = (verts[4] - verts[5]).length() * scale;

    let center = verts.iter().sum::<Vec3>() / verts.len() as f32;

    let x_axis = verts[1] - verts[0];
    let y_axis = (verts[3] - verts[2]).normalize();
    let z_axis = x_axis.cross(y_axis).normalize();
    let x_axis = y_axis.cross(z_axis);

    (
        RagdollShape::Box {
            half_extents: Vec3::new(x * 0.5, y * 0.5, z * 0.5),
        },
        Transform::from_translation(center)
            .with_rotation(Quat::from_mat3(&Mat3::from_cols(x_axis, y_axis, z_axis))),
    )
}

/// Observer: on [`TeardownCharacter`] or [`RefitCharacter`], tear down all
/// humentity-owned physics state so only a bare state blob remains.
pub(crate) fn on_teardown_character(
    trigger: On<TeardownCharacter>,
    characters: Query<(), With<CharacterRef>>,
    mut colliders: Query<&mut CharacterColliders>,
    mut commands: Commands,
) {
    teardown_character_physics(
        trigger.event().0,
        &characters,
        &mut colliders,
        &mut commands,
    );
}

/// Observer for [`RefitCharacter`]: same physics teardown, so the collider
/// spawn re-runs from current morph weights after the fit rebuilds.
pub(crate) fn on_refit_character(
    trigger: On<RefitCharacter>,
    characters: Query<(), With<CharacterRef>>,
    mut colliders: Query<&mut CharacterColliders>,
    mut commands: Commands,
) {
    teardown_character_physics(
        trigger.event().0,
        &characters,
        &mut colliders,
        &mut commands,
    );
}

fn teardown_character_physics(
    character_entity: Entity,
    characters: &Query<(), With<CharacterRef>>,
    colliders: &mut Query<&mut CharacterColliders>,
    commands: &mut Commands,
) {
    if characters.get(character_entity).is_err() {
        return; // Transient: teardown raced character despawn.
    }
    if let Ok(mut character_colliders) = colliders.get_mut(character_entity) {
        for ragdoll_entity in character_colliders.ragdoll_entities.drain(..) {
            commands.entity(ragdoll_entity).despawn();
        }
        character_colliders.collider_entities.clear();
        character_colliders.geometry = ColliderGeometry::default();
    }
    commands
        .entity(character_entity)
        .remove::<CharacterColliders>()
        .remove::<NeedsColliders>()
        .remove::<PendingRagdollApply>();
}
