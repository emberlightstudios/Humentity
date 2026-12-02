use crate::{
    loaders::{CharacterShape, MhcloAsset, MhcloVertexMap},
    mesh_ops::{
        fix_normals, fix_normals_multiple, generate_mhid_lookup, generate_vertex_map,
        get_uv_coords, get_vertex_normals, get_vertex_positions, get_vertex_tangents,
        set_asset_rig_arrays,
    },
    morphs::adjust_helpers_to_morphs,
    prelude::*,
    rigs::RigSpec,
};
use bevy::mesh::morph::MorphAttributes;
use bevy::platform::collections::HashMap;
use bevy::{asset::RenderAssetUsages, prelude::*};
use std::sync::{Arc, RwLock};

/// Overrides the template shapes for a part
#[derive(Component, Deref, Clone, Eq, PartialEq, Hash, Debug)]
pub struct TemplateOverride(pub Handle<CharacterTemplate>);

/// Collection of parts that should be stitched together.  This will
/// spawn siblings for each part then despawn this entity.
#[derive(Component, Clone, Deref, DerefMut, Eq, PartialEq, Hash, Debug)]
pub struct StitchedParts(pub Vec<StitchedPart>);

#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct StitchedPart {
    pub(crate) part: Handle<MhcloAsset>,
    pub(crate) template_override: Option<TemplateOverride>,
    pub(crate) lod: usize,
}

impl From<Handle<MhcloAsset>> for StitchedPart {
    fn from(part: Handle<MhcloAsset>) -> Self {
        Self {
            part,
            template_override: None,
            lod: 0,
        }
    }
}

impl StitchedPart {
    pub fn with_template_override(mut self, template: Handle<CharacterTemplate>) -> Self {
        self.template_override = Some(TemplateOverride(template));
        self
    }

    pub const fn with_lod(mut self, lod: usize) -> Self {
        self.lod = lod;
        self
    }
}

pub fn shape_mesh_from_helpers_mhclo(
    mesh: &Mesh,
    mhclo: &MhcloAsset,
    helpers: &[Vec3],
    mhid_lookup: &[u16],
    bevy_vertex_map: &HashMap<u16, Vec<u16>>,
) -> Mesh {
    let mut vertices = get_vertex_positions(mesh);
    for (vert, mh_asset_vertex) in mhid_lookup.iter().enumerate() {
        let hm = &mhclo.helper_map[*mh_asset_vertex as usize];
        match hm {
            MhcloVertexMap::SingleVertex(i) => {
                vertices[vert] = helpers[*i as usize];
            }
            MhcloVertexMap::Triangle {
                helper_verts,
                helper_weights,
                helper_offset,
            } => {
                let mut position = Vec3::ZERO;
                for i in 0..3 {
                    let mh_vert = helper_verts[i];
                    let wt = helper_weights[i];
                    if let Some(mh_helper_position) = helpers.get(mh_vert as usize) {
                        position += *mh_helper_position * wt;
                    }
                }
                let offset = mhclo.get_offset_scale_mhclo(helpers) * helper_offset;
                vertices[vert] = position + offset;
            }
        }
    }

    let mut mesh = Mesh::new(
        bevy::mesh::PrimitiveTopology::TriangleList,
        RenderAssetUsages::default(),
    )
    .with_inserted_attribute(Mesh::ATTRIBUTE_POSITION, vertices)
    .with_inserted_attribute(Mesh::ATTRIBUTE_UV_0, get_uv_coords(mesh))
    .with_inserted_indices(mesh.indices().unwrap_or_else(|| {
        panic!("proxy mesh has no index buffer: humentity meshes must be indexed triangle lists (check the proxy .obj)")
    }).clone())
    .with_computed_area_weighted_normals()
    .with_generated_tangents()
    .expect("tangent generation failed on the morphed proxy mesh: degenerate triangles after morphing (check extreme morph weights)");
    fix_normals(&mut mesh, bevy_vertex_map);
    mesh
}

pub(crate) fn build_final_mesh_mhclo(
    mhclo: &MhcloAsset,
    input_mesh: &Mesh,
    mesh_verts: &ObjVertsAsset,
    shapes: &[CharacterShape],
    mh_morphs: Arc<RwLock<HashMap<&'static str, TargetAsset>>>,
    basemesh: Arc<Vec<Vec3>>,
    _rig_spec: &RigSpec,
    lod_bone_names: &[&'static str],
    lod_weights: &HashMap<&'static str, HashMap<u16, f32>>,
) -> (Mesh, Vec<String>) {
    let vertices = get_vertex_positions(input_mesh);
    let vertex_map = generate_vertex_map(&mesh_verts.vertices, &vertices);
    let mhid_lookup = generate_mhid_lookup(&vertex_map);

    let mut input_mesh =
        shape_mesh_from_helpers_mhclo(input_mesh, mhclo, &basemesh, &mhid_lookup, &vertex_map);

    let mut meshes = vec![];
    for shape in shapes.iter() {
        let helpers = adjust_helpers_to_morphs(&shape.morphs, &mh_morphs, &basemesh)
            .unwrap_or_else(|e| panic!("mesh build for shape '{}': {e} (check the shape's morph names against the morph targets and manifest)", shape.name()));
        let mesh =
            shape_mesh_from_helpers_mhclo(&input_mesh, mhclo, &helpers, &mhid_lookup, &vertex_map);
        meshes.push(mesh);
    }

    let mut morph_names = vec![];
    if !shapes.is_empty() {
        let base_positions = get_vertex_positions(&input_mesh);
        let base_normals = get_vertex_normals(&input_mesh);
        let base_tangents = get_vertex_tangents(&input_mesh).expect("Failed to get tangents");
        let mut morphs = vec![];

        for (is, shape_mesh) in meshes.iter().enumerate() {
            let mut morph = Vec::<MorphAttributes>::new();
            let shape_positions = get_vertex_positions(shape_mesh);
            let shape_normals = get_vertex_normals(shape_mesh);
            let shape_tangents =
                get_vertex_tangents(shape_mesh).expect("Shape meshes should always have tangents");

            for vtx in 0..base_positions.len() {
                morph.push(MorphAttributes::from([
                    shape_positions[vtx] - base_positions[vtx],
                    shape_normals[vtx] - base_normals[vtx],
                    shape_tangents[vtx] - base_tangents[vtx],
                ]));
            }

            morph_names.push(shapes[is].name().to_string());
            morphs.push(morph.into_iter());
        }
        let morph_attributes: Vec<MorphAttributes> = morphs.into_iter().flatten().collect();
        input_mesh.set_morph_targets(morph_attributes);
    }

    set_asset_rig_arrays(
        &mut input_mesh,
        &mhid_lookup,
        &mhclo.helper_map,
        lod_bone_names,
        lod_weights,
    );

    (input_mesh, morph_names)
}

pub(crate) fn build_final_meshes_mhclo(
    mhclos: &[MhcloAsset],
    input_meshes: &mut [Mesh],
    mesh_verts: &[ObjVertsAsset],
    shapes_per_mesh: &[Vec<CharacterShape>],
    mh_morphs: Arc<RwLock<HashMap<&'static str, TargetAsset>>>,
    basemesh: Arc<Vec<Vec3>>,
    _rig_spec: &RigSpec,
    lod_bone_names: &[&'static str],
    lod_weights: &HashMap<&'static str, HashMap<u16, f32>>,
) -> (Vec<Mesh>, Vec<Vec<String>>) {
    let mut mhid_lookup = vec![];
    let mut vertex_map = vec![];

    let n_meshes = input_meshes.len();
    for i in 0..n_meshes {
        let mesh = &input_meshes[i];
        let vertices = get_vertex_positions(mesh);
        vertex_map.push(generate_vertex_map(&mesh_verts[i].vertices, &vertices));
        mhid_lookup.push(generate_mhid_lookup(&vertex_map[i]));
        input_meshes[i] = shape_mesh_from_helpers_mhclo(
            mesh,
            &mhclos[i],
            &basemesh,
            &mhid_lookup[i],
            &vertex_map[i],
        );
    }

    // Smooth the base meshes across parts.  Adjacent parts duplicate their cut
    // ring vertices at bitwise-identical positions, so averaging by position is
    // what removes the normal discontinuity along a seam; doing it per part (as
    // the single-mesh path does) leaves each side of a cut with its own normal.
    {
        let mut base_meshes: Vec<&mut Mesh> = input_meshes.iter_mut().collect();
        fix_normals_multiple(&mut base_meshes);
    }

    // Key by (mesh index, shape name): two templates may define the same shape
    // name with different morph maps, and each mesh needs its own fitted
    // variant. A bare shape-name key would share the first-built entry across
    // templates and meshes with different geometry.
    let mut shape_meshes: HashMap<(usize, String), Option<Mesh>> = HashMap::default();
    for (i_mesh, mesh) in input_meshes.iter().enumerate() {
        let mesh_template_shapes = &shapes_per_mesh[i_mesh];
        let mut mesh_shapes = vec![];
        for mesh_shape in mesh_template_shapes.iter() {
            let helpers = adjust_helpers_to_morphs(&mesh_shape.morphs, &mh_morphs, &basemesh)
                .unwrap_or_else(|e| panic!("stitched mesh {i_mesh} shape '{}': {e} (check the shape's morph names against the morph targets and manifest)", mesh_shape.name()));
            mesh_shapes.push(Some(shape_mesh_from_helpers_mhclo(
                mesh,
                &mhclos[i_mesh],
                &helpers,
                &mhid_lookup[i_mesh],
                &vertex_map[i_mesh],
            )));
        }
        for (mesh_shape, fitted) in mesh_template_shapes.iter().zip(mesh_shapes) {
            shape_meshes.insert((i_mesh, mesh_shape.name().to_string()), fitted);
        }
    }

    // Smooth each blend shape across the parts that carry it.  This has to be a
    // separate pass from the per-part fit: the seam only closes if the shape
    // meshes of adjacent parts are averaged together, not each part's own
    // variants among themselves.
    let mut shape_names: Vec<String> = vec![];
    for shapes in shapes_per_mesh {
        for shape in shapes {
            if !shape_names.iter().any(|name| name == shape.name()) {
                shape_names.push(shape.name().to_string());
            }
        }
    }
    for name in shape_names {
        let mut group: Vec<&mut Mesh> = shape_meshes
            .iter_mut()
            .filter(|((_, shape_name), _)| shape_name == &name)
            .filter_map(|(_, mesh)| mesh.as_mut())
            .collect();
        if group.len() > 1 {
            fix_normals_multiple(&mut group);
        }
    }

    let mut morph_names = vec![];

    for i_mesh in 0..n_meshes {
        let mut names = vec![];
        let mesh_template_shapes = &shapes_per_mesh[i_mesh];

        if !mesh_template_shapes.is_empty() {
            let base_positions = get_vertex_positions(&input_meshes[i_mesh]);
            let base_normals = get_vertex_normals(&input_meshes[i_mesh]);
            let base_tangents =
                get_vertex_tangents(&input_meshes[i_mesh]).expect("Failed to get tangents");
            let mut morph_attrs = vec![];

            for shape in mesh_template_shapes.iter() {
                let Some(Some(shape_mesh)) = shape_meshes.get(&(i_mesh, shape.name().to_string()))
                else {
                    continue;
                };
                let mut morph = Vec::<MorphAttributes>::new();

                let shape_positions = get_vertex_positions(shape_mesh);
                let shape_normals = get_vertex_normals(shape_mesh);
                let shape_tangents = get_vertex_tangents(shape_mesh)
                    .expect("Shape meshes should always have tangents");

                for vtx in 0..base_positions.len() {
                    morph.push(MorphAttributes::from([
                        shape_positions[vtx] - base_positions[vtx],
                        shape_normals[vtx] - base_normals[vtx],
                        shape_tangents[vtx] - base_tangents[vtx],
                    ]));
                }

                names.push(shape.name().to_string());
                morph_attrs.push(morph.into_iter());
            }
            let morph_attributes: Vec<MorphAttributes> =
                morph_attrs.into_iter().flatten().collect();
            input_meshes[i_mesh].set_morph_targets(morph_attributes);
        }
        morph_names.push(names);

        set_asset_rig_arrays(
            &mut input_meshes[i_mesh],
            &mhid_lookup[i_mesh],
            &mhclos[i_mesh].helper_map,
            lod_bone_names,
            lod_weights,
        );
    }

    (input_meshes.to_vec(), morph_names)
}
