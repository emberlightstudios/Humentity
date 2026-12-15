//! Character templates: an ordered list of labelled shape handles.
//!
//! The mesh build turns each shape into one morph target, in this order, so the
//! order is the contract between a template and a character's weight vector.
//! Shapes carry all the morph data; see [`crate::loaders::CharacterShape`].
//!
//! Each shape carries a group label. The label is metadata only: the shape
//! blend is still `base + Σ weight × delta` over every shape in template order,
//! and whether a profile's weights should be normalised within one group (for
//! example four mouth shapes beside four eye shapes) or across the whole
//! template (eight interchangeable full-face shapes) is the author's choice.
//! Consumers that want one category of shapes (a collision field built from the
//! body shapes only) filter by label with [`CharacterTemplate::shapes_in`].
//!
//! Build-once: create the template fully, add it to the asset store, then never
//! mutate it. Mesh builds are cached by template handle, so pushing or clearing
//! shapes after meshes exist serves stale cached meshes with no error. A variant
//! is a new template, not an edit.

use std::sync::Arc;

use bevy::asset::{AssetLoader, LoadContext, io::Reader};
use bevy::ecs::intern::Internable;
use bevy::platform::collections::HashSet;
use bevy::prelude::*;

use crate::loaders::CharacterShape;
use crate::NAME_INTERNER;

/// One shape on a template with the group label it was authored under.
///
/// The group is a label, not a weighting rule: the runtime applies the profile's
/// weights as written, in template order.
#[derive(Clone, Debug)]
pub struct TemplateShape {
    pub shape: Handle<CharacterShape>,
    /// Interned through [`NAME_INTERNER`], so labels compare without allocation.
    pub group: &'static str,
}

impl From<(&'static str, Handle<CharacterShape>)> for TemplateShape {
    fn from((group, shape): (&'static str, Handle<CharacterShape>)) -> Self {
        Self { shape, group }
    }
}

#[derive(Asset, TypePath, Clone, Debug, Default)]
pub struct CharacterTemplate {
    /// Set by the asset loader from the file stem. Empty for code-constructed templates.
    pub name: String,
    pub shapes: Vec<TemplateShape>,
}

impl CharacterTemplate {
    /// A template from `(group, shape)` entries, in mesh-build order. Each entry
    /// names its own group; a static label is passed directly, a dynamic one
    /// must be interned through [`NAME_INTERNER`] first.
    pub fn new(
        shapes: impl IntoIterator<Item = (&'static str, Handle<CharacterShape>)>,
    ) -> Self {
        Self {
            name: String::new(),
            shapes: shapes
                .into_iter()
                .map(|(group, shape)| TemplateShape { shape, group })
                .collect(),
        }
    }

    /// The template's shapes that carry `group`, in template order.
    pub fn shapes_in<'a>(&'a self, group: &'a str) -> impl Iterator<Item = &'a TemplateShape> {
        self.shapes.iter().filter(move |entry| entry.group == group)
    }

    /// Every shape handle resolved, in template order. `None` until they all
    /// load — a partial list would misalign weights, so this never skips one.
    pub fn resolved_shapes<'a>(
        &'a self,
        shapes: &'a Assets<CharacterShape>,
    ) -> Option<Vec<&'a CharacterShape>> {
        self.shapes
            .iter()
            .map(|entry| shapes.get(&entry.shape))
            .collect()
    }
}

/// Shape names come from the asset file stem (`<name>.shape.toml`), so the
/// loader can reject a template that lists one twice without loading it.
fn shape_name_from_path(path: &str) -> Option<&str> {
    std::path::Path::new(path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.strip_suffix(".shape"))
}

#[derive(Default, TypePath)]
pub struct CharacterTemplateAssetLoader;

impl AssetLoader for CharacterTemplateAssetLoader {
    type Asset = CharacterTemplate;
    type Settings = ();
    type Error = Arc<std::io::Error>;

    async fn load(
        &self,
        reader: &mut dyn Reader,
        _settings: &Self::Settings,
        load_context: &mut LoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        #[derive(serde::Deserialize)]
        struct RawGroup {
            name: String,
            shapes: Vec<String>,
        }
        #[derive(serde::Deserialize)]
        struct RawTemplate {
            #[serde(rename = "group")]
            groups: Vec<RawGroup>,
        }

        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.map_err(Arc::new)?;
        let text = String::from_utf8(bytes)
            .map_err(|e| Arc::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;
        let raw: RawTemplate = toml::from_str(&text)
            .map_err(|e| Arc::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))?;

        let mut seen: HashSet<String> = HashSet::default();
        let mut entries = Vec::new();
        for group in raw.groups {
            if group.name.is_empty() {
                return Err(Arc::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "template group has an empty name",
                )));
            }
            let group_name: &'static str = NAME_INTERNER.intern(&group.name).leak();
            for shape_path in group.shapes {
                // A profile's weight table is keyed by shape name, so one shape
                // listed under two groups would give that name two meanings.
                let name = shape_name_from_path(&shape_path).unwrap_or(shape_path.as_str());
                if !seen.insert(name.to_string()) {
                    return Err(Arc::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "template lists shape '{name}' more than once; profile weights are keyed by shape name, so each shape may appear once across all groups"
                        ),
                    )));
                }
                entries.push(TemplateShape {
                    shape: load_context.load::<CharacterShape>(shape_path),
                    group: group_name,
                });
            }
        }
        let mut template = CharacterTemplate {
            name: String::new(),
            shapes: entries,
        };

        let name = load_context
            .path()
            .path()
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("unnamed");
        template.name = name.to_string();
        Ok(template)
    }
}
