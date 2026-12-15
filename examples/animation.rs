//! Animation retargeting showcase: three babies side by side, one per path.
//! These define the CPU posing pipeline only.  GPU posing is separate.
//!
//! All clips are authored on the reference rig (unmorphed base mesh). The baby
//! shape rescales bones, so reference-proportioned translations must be fixed
//! somewhere. Each baby fixes them in a different place, and the marker on
//! each character decides which system (if any) runs for it:
//!
//! 1) Right — `rotation-only`, the old loader path. The custom
//!    [`RotationOnlyAnimationAssetLoader`] keeps rotation + scale on every bone
//!    but translation tracks on the root bone only; non-root translations are
//!    dropped at import. [`RootOnlyRetargeting`] on the character runs only
//!    `rescale_root_bone_translation` (root Y rescale + XZ zero). Cheap per
//!    frame and mostly correct as anatomical joints are rotation driven.
//!    Drawback: any motion that lives in bone translations (hips sway,
//!    stretchy/animated-length bones) is gone for good — the curves no longer
//!    exist.  You may notice slight skating due to hip sway being removed
//!    from the clip.  Slight sacrifice of animation fidelity.
//!
//! 2) Middle — `dynamic`, the new live path. No custom loader: Bevy's built-in
//!    glTF clip loader keeps every track untouched, and
//!    [`DynamicRetargeting`] on the character runs `rescale_dynamic_retargeting`,
//!    which fixes root (Y + XZ, same math as root-only) plus every other bone
//!    (length ratio + direction fix from the fit cache) per frame. Handles any
//!    clip on any shape, including shapes that change at runtime. Drawback: a
//!    per-frame pass over every corrected bone on every animated character —
//!    the most expensive of the three, about 20% fps drop in my stress tests.
//!
//! 3) Left — `baked`, the new import-time path. No marker, no system: the
//!    [`ShapeBakedAnimationAssetLoader`] rewrites every translation track
//!    (root XZ zero + Y rescale, plus the same per-bone ratio/direction math
//!    as dynamic) into the curves once per listed shape. Zero per-frame cost
//!    and exact for those shapes. Drawbacks: one baked clip variant per shape
//!    (memory × shapes), and playing it on any other shape is wrong.  Will not work
//!    well with a character who is a blend of different macro shapes.  Needs
//!    corrections up front via [`shape_baked_corrections_for_shape`] passed as
//!    a `shape_bakes` list with `load_builder().with_settings(...)` — one
//!    outer load holds every shape's clips, so list all shapes now (adding one
//!    later means reloading).  Use if you have a small fixed number of shape
//!    archetypes.  Memory usage scales with num shapes * num clips.
//!
//! A raw GLB scene spawns behind as the unretargeted reference. The baked baby
//! needs the shape's corrections before its clip can load: this example
//! derives them from `CharacterShapeProfile` + `CharacterTemplate` (baked deltas)
//! + `BaseMesh` + `RigData` + `VertexGroups`, retrying until the core assets
//!   are ready and the template deltas are baked.
//!
//! Important notes:
//!  - AnimationTargetId matching requires you to leave the base object name as its
//!    default from blender. This is "Human.rig" after you add a rig. Do not change it.
//!  - Retargeting assumes that all animation clips are authored on a humanoid with the
//!    shape of the base mesh with no morphs applied. Remove all morphs from your human
//!    before authoring animation clips.

mod shared;

use std::f32::consts::PI;

use bevy::{prelude::*, world_serialization::WorldInstanceReady};
use humentity::prelude::*;
use shared::setup_app;

const BABY: &str = "baby";

fn main() {
    let mut app = setup_app();

    app.add_systems(
        Update,
        add_humans.run_if(resource_exists::<HumentityAssetsReady>),
    )
    .add_systems(Update, (load_baked_clip, play_graph, add_graph))
    .run();
}

// Hold handle refs to keep the clip assets alive. One entry per path: each
// baby plays a different clip asset, and its marker decides which fixup (if
// any) runs for it. `baked_profile` remembers the baked baby's profile so the
// corrections can be derived on a later frame once template deltas are baked.
#[derive(Resource, Default)]
struct ShowcaseAnimations {
    rot_only_clips: Option<Handle<RotationOnlyAnimationAsset>>,
    dynamic_clip: Option<Handle<AnimationClip>>,
    baked_clips: Option<Handle<ShapeBakedAnimationAsset>>,
    baked_profile: Option<Handle<CharacterShapeProfile>>,
}

#[derive(Component, Clone)]
struct AnimationIndex(AnimationNodeIndex);

/// Which baby a graph belongs to. `add_graph` matches each character against
/// this so each baby plays its own clip asset with its own marker-driven fixup.
#[derive(Component, Clone, Copy, PartialEq, Eq)]
enum ShowcaseBaby {
    RotationOnly,
    Dynamic,
    Baked,
}

fn add_humans(
    mut commands: Commands,
    asset_server: Res<AssetServer>,
    mut mesh_builder: ResMut<MhcloMeshBuilder>,
    mut graphs: ResMut<Assets<AnimationGraph>>,
    mut templates: ResMut<Assets<CharacterTemplate>>,
    mut shape_assets: ResMut<Assets<CharacterShape>>,
    mut profile_assets: ResMut<Assets<CharacterShapeProfile>>,
    animations: Option<ResMut<ShowcaseAnimations>>,
    mut done: Local<bool>,
) {
    let Some(mut animations) = animations else {
        commands.insert_resource(ShowcaseAnimations::default());
        return;
    };
    if *done {
        return;
    }
    let mut morph_targets = MorphTargets::default();
    morph_targets.insert("age", 0.);

    let shape_handle = shape_assets.add(CharacterShape::new(BABY, morph_targets));
    let template_handle = templates.add(CharacterTemplate::new([("body", shape_handle)]));

    // Spawn the raw GLB animation scene for comparison, includes basemesh+helpers
    let clip_handle =
        asset_server.load(GltfAssetLabel::Animation(0).from_asset("animation/idle.glb"));
    let (graph, index) = AnimationGraph::from_clip(clip_handle);
    let graph_handle = graphs.add(graph);

    commands
        .spawn((
            WorldAssetRoot(
                asset_server.load(GltfAssetLabel::Scene(0).from_asset("animation/idle.glb")),
            ),
            Transform::from_translation(Vec3::new(0., 0., 3.))
                .with_rotation(Quat::from_rotation_y(PI)),
            AnimationIndex(index),
            AnimationGraphHandle(graph_handle),
        ))
        .observe(on_gltf_scene_ready);

    // Create the morphable base mesh (one part asset, three characters).
    let basemesh_part = asset_server.load::<MhcloAsset>("proxymeshes/basemesh/basemesh.proxy");

    mesh_builder.trigger(LoadAssetMeshJob::Single {
        part: basemesh_part.clone(),
        template_handle: template_handle.clone(),
        skeleton_lod: MeshBuildLod::Cpu(0),
    });

    // Spawn three babies side by side. Markers decide the fixup: left owns
    // root only, middle owns root + bones, right owns nothing (baked).
    let mut baby_morphs = MorphTargets::default();
    baby_morphs.insert(BABY, 1.);
    let rot_only_profile = profile_assets.add(CharacterShapeProfile::new(
        template_handle.clone(),
        baby_morphs.clone(),
    ));
    let dynamic_profile = profile_assets.add(CharacterShapeProfile::new(
        template_handle.clone(),
        baby_morphs.clone(),
    ));
    let baked_profile_handle =
        profile_assets.add(CharacterShapeProfile::new(template_handle, baby_morphs));
    commands.spawn((
        Transform::from_translation(Vec3::new(-2., 0., 0.)),
        Name::new("RotationOnly"),
        InheritedVisibility::default(),
        AnimationPlayer::default(),
        CharacterRef(rot_only_profile),
        BuildCpuSkeleton,
        RootOnlyRetargeting,
        ShowcaseBaby::RotationOnly,
        children![(
            Name::new("Mesh"),
            CharacterPart {
                mesh: basemesh_part.clone(),
                skeleton_lod: 0
            },
        )],
    ));
    commands.spawn((
        Transform::from_translation(Vec3::new(0., 0., 0.)),
        Name::new("Dynamic"),
        InheritedVisibility::default(),
        AnimationPlayer::default(),
        CharacterRef(dynamic_profile),
        BuildCpuSkeleton,
        DynamicRetargeting,
        ShowcaseBaby::Dynamic,
        children![(
            Name::new("Mesh"),
            CharacterPart {
                mesh: basemesh_part.clone(),
                skeleton_lod: 0
            },
        )],
    ));
    // Baked carries no retarget marker (clip remapped at import) but still
    // needs bones: it plays on the CPU skeleton like the others.
    commands.spawn((
        Transform::from_translation(Vec3::new(2., 0., 0.)),
        Name::new("Baked"),
        InheritedVisibility::default(),
        AnimationPlayer::default(),
        CharacterRef(baked_profile_handle.clone()),
        BuildCpuSkeleton,
        ShowcaseBaby::Baked,
        children![(
            Name::new("Mesh"),
            CharacterPart {
                mesh: basemesh_part,
                skeleton_lod: 0
            },
        )],
    ));

    // Root-only strips non-root translations at import (cheapest runtime,
    // loses bone-translation motion). Dynamic uses Bevy's loader untouched
    // (any clip, any shape, per-frame cost). The baked load below retries
    // until morphs are ready; it rewrites every track to this baby shape at
    // import (zero runtime, one asset per shape).
    if animations.rot_only_clips.is_none() {
        animations.rot_only_clips =
            Some(asset_server.load::<RotationOnlyAnimationAsset>("animation/idle.glb"));
    }
    if animations.dynamic_clip.is_none() {
        animations.dynamic_clip =
            Some(asset_server.load(GltfAssetLabel::Animation(0).from_asset("animation/idle.glb")));
    }
    animations.baked_profile = Some(baked_profile_handle);

    *done = true;
    info!("Babies created");
}

/// Derives the baked baby's corrections once template deltas are baked, then loads the
/// clip with those settings in a single multi-shape loader pass. One outer
/// load holds every shape's clips under `{clip}.{suffix}` labels, so a second
/// shape never dedups onto the first shape's bake. Retries until every input
/// exists; adding a shape later means reloading with the longer list.
fn load_baked_clip(
    asset_server: Res<AssetServer>,
    basemesh_vertices: Option<Res<BaseMesh>>,
    templates: Res<Assets<CharacterTemplate>>,
    profile_assets: Res<Assets<CharacterShapeProfile>>,
    shape_assets: Res<Assets<CharacterShape>>,
    rig_data: Option<Res<RigData>>,
    vertex_groups: Option<Res<VertexGroups>>,
    lod_config: Option<Res<SkeletonLodConfig>>,
    animations: Option<ResMut<ShowcaseAnimations>>,
) {
    let Some(mut animations) = animations else {
        return;
    };
    if animations.baked_clips.is_some() {
        return;
    }
    let Some(baked_profile_handle) = animations.baked_profile.clone() else {
        return;
    };
    let (Some(basemesh_vertices), Some(rig_data), Some(vertex_groups)) =
        (basemesh_vertices, rig_data, vertex_groups)
    else {
        return;
    };
    let Some(profile) = profile_assets.get(&baked_profile_handle).cloned() else {
        return;
    };
    let Some(rig_spec) = rig_data.0.as_ref() else {
        return;
    };
    let Ok(corrections) = shape_baked_corrections_for_shape(
        &profile,
        &templates,
        &shape_assets,
        &basemesh_vertices,
        rig_spec,
        &vertex_groups,
        skeleton_merge_config_for(lod_config.as_deref()),
    ) else {
        return;
    };
    let baked_clips = asset_server
        .load_builder()
        .with_settings(move |settings: &mut ShapeBakedAnimationSettings| {
            settings.shape_bakes = vec![ShapeBakeRequest {
                shape_suffix: BABY.to_string(),
                shape_corrections: corrections.clone(),
            }];
        })
        .load("animation/idle.glb");
    animations.baked_clips = Some(baked_clips);
}

fn on_gltf_scene_ready(
    trigger: On<WorldInstanceReady>,
    q: Query<(&AnimationIndex, &AnimationGraphHandle)>,
    mut players: Query<&mut AnimationPlayer>,
    children: Query<&Children>,
    mut commands: Commands,
) {
    let (index, graph) = q.get(trigger.entity).unwrap();
    for child in children.iter_descendants(trigger.entity) {
        if let Ok(mut player) = players.get_mut(child) {
            commands.entity(child).insert(graph.clone());
            player.play(index.0).repeat();
            return;
        }
    }
}

fn add_graph(
    mut commands: Commands,
    mut graphs: ResMut<Assets<AnimationGraph>>,
    rotation_only_clips: Res<Assets<RotationOnlyAnimationAsset>>,
    baked_clips: Res<Assets<ShapeBakedAnimationAsset>>,
    clips: Res<Assets<AnimationClip>>,
    animations: Option<Res<ShowcaseAnimations>>,
    mut character_player: Query<
        (Entity, &mut AnimationPlayer, &ShowcaseBaby),
        Without<AnimationGraphHandle>,
    >,
) {
    let Some(animations) = animations else {
        return;
    };
    // Each baby plays its own clip asset: root-only and baked come from their
    // custom asset maps (baked under `{clip}.{suffix}` keys from the single
    // multi-shape load), dynamic is a plain Bevy clip handle.
    for (entity, mut player, baby) in &mut character_player {
        let clip_handle = match baby {
            ShowcaseBaby::RotationOnly => {
                let Some(handle) = animations.rot_only_clips.as_ref() else {
                    continue;
                };
                let Some(clips_map) = rotation_only_clips.get(handle) else {
                    continue;
                };
                let Some(root_clip) = clips_map.clips.get("Idle-loop") else {
                    continue;
                };
                root_clip.clone()
            }
            ShowcaseBaby::Dynamic => {
                let Some(dynamic) = animations.dynamic_clip.as_ref() else {
                    continue;
                };
                if clips.get(dynamic).is_none() {
                    continue;
                }
                dynamic.clone()
            }
            ShowcaseBaby::Baked => {
                let Some(handle) = animations.baked_clips.as_ref() else {
                    continue;
                };
                let Some(clips_map) = baked_clips.get(handle) else {
                    continue;
                };
                let baked_key = format!("Idle-loop.{BABY}");
                let Some(baked_clip) = clips_map.clips.get(baked_key.as_str()) else {
                    continue;
                };
                info!("baked baby playing clip id {:?}", baked_clip.id());
                baked_clip.clone()
            }
        };
        let (graph, index) = AnimationGraph::from_clip(clip_handle);
        commands.entity(entity).insert((
            AnimationIndex(index),
            AnimationGraphHandle(graphs.add(graph)),
        ));
        player.play(index).repeat();
        info!("Adding graph handle to showcase baby");
    }
}

fn play_graph(
    mut players: Query<(&mut AnimationPlayer, &AnimationIndex), Added<AnimationGraphHandle>>,
) {
    for (mut player, node_index) in players.iter_mut() {
        player.play(node_index.0).repeat();
    }
}
