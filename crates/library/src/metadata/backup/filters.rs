//! Translate folder predicates before preview. A document-provider key
//! cannot be used as a path on another device.
use super::*;
use crate::{CompareOp, Field, Filter, TrackQuery, Value};
type Mapped<T> = std::result::Result<T, &'static str>;

pub(super) fn uses_folders(raw: &str) -> bool {
    raw.contains("\"root\"") || raw.contains("\"path\"")
}

#[derive(Default)]
pub(super) struct Folders {
    targets: HashMap<i64, Option<i64>>,
    sources: HashMap<i64, Option<i64>>,
    single_source: Option<i64>,
    opaque: HashSet<i64>,
    paths: HashMap<(i64, String), Option<String>>,
}

impl Folders {
    pub fn note_sources(&mut self, tracks: &[Song]) {
        if let Some(first) = tracks.first()
            && first.root_id > 0
            && tracks.iter().all(|t| t.root_id == first.root_id)
        {
            self.single_source = Some(first.root_id);
        }
    }
    pub fn add(&mut self, source: &Song, dest: &Song) {
        let root = source.root_id;
        let target = self.targets.entry(root).or_insert(Some(dest.root_id));
        if *target != Some(dest.root_id) {
            *target = None;
        }
        // Record every edge, including those from an already split source.
        let prior = self.sources.entry(dest.root_id).or_insert(Some(root));
        if *prior != Some(root) {
            *prior = None;
        }
        if source.opaque_path || dest.opaque_path {
            self.opaque.insert(root);
            return;
        }
        let mut from = source.relative_path.as_str();
        let mut to = dest.relative_path.as_str();
        loop {
            let path = self
                .paths
                .entry((root, from.into()))
                .or_insert_with(|| Some(to.into()));
            if path.as_deref() != Some(to) {
                *path = None
            }
            let Some((parent, _)) = from.rsplit_once('/') else {
                break;
            };
            let Some((other, _)) = to.rsplit_once('/') else {
                break;
            };
            from = parent;
            to = other;
        }
    }
    pub fn root(&self, id: i64) -> Option<i64> {
        let dest = self.targets.get(&id).copied().flatten()?;
        (self.sources.get(&dest) == Some(&Some(id))).then_some(dest)
    }
    pub fn mapped_targets(&self) -> impl Iterator<Item = i64> + '_ {
        self.targets.keys().filter_map(|&id| self.root(id))
    }
    fn path(&self, root: Option<i64>, text: &mut String) -> Mapped<()> {
        let id = root.ok_or("path")?;
        if self.opaque.contains(&id)
            || self.root(id).is_none()
            || text.starts_with('/')
            || text.contains("://")
            || text.split('/').any(|p| matches!(p, ".." | "."))
        {
            return Err("path");
        }
        let suffix = if text.ends_with('/') { "/" } else { "" };
        let prefix = text.trim_end_matches('/');
        let target = self
            .paths
            .get(&(id, prefix.to_owned()))
            .and_then(Option::as_ref)
            .ok_or("path")?;
        *text = format!("{target}{suffix}");
        Ok(())
    }
    fn predicate(&self, f: &mut Filter, root: Option<i64>) -> Mapped<()> {
        match f {
            Filter::And { all } => {
                let mut scope = root;
                for child in all.iter() {
                    if let Filter::Compare {
                        field: Field::Root,
                        op: CompareOp::Eq,
                        value: Value::Int(id),
                    } = child
                    {
                        if scope.is_some_and(|s| s != *id) {
                            return Err("folder");
                        }
                        scope = Some(*id);
                    }
                }
                for child in all {
                    self.predicate(child, scope)?
                }
            }
            Filter::Or { any } => {
                for child in any {
                    self.predicate(child, root)?
                }
            }
            Filter::Not { filter } => self.predicate(filter, root)?,
            Filter::Compare {
                field: Field::Root,
                op: CompareOp::Eq | CompareOp::Ne,
                value: Value::Int(id),
            } => {
                *id = self.root(*id).ok_or("folder")?;
            }
            Filter::Compare {
                field: Field::Root, ..
            } => return Err("folder"),
            Filter::Text {
                field: Field::Path,
                text,
                ..
            }
            | Filter::Compare {
                field: Field::Path,
                value: Value::Text(text),
                ..
            } => {
                if root.is_some() {
                    self.path(root, text)?;
                } else {
                    // A standalone relative path is safe only when its source
                    // folder is unambiguous. Scope it explicitly on the target.
                    let id = self.single_source.ok_or("path")?;
                    self.path(Some(id), text)?;
                    *f = Filter::And {
                        all: vec![
                            Filter::Compare {
                                field: Field::Root,
                                op: CompareOp::Eq,
                                value: Value::Int(self.root(id).ok_or("folder")?),
                            },
                            std::mem::take(f),
                        ],
                    };
                }
            }
            _ => (),
        }
        Ok(())
    }
}

impl Matches {
    pub fn remap_query(&self, q: &mut TrackQuery) -> Mapped<()> {
        if self.same {
            return Ok(());
        }
        self.folders.predicate(&mut q.filter, None)?;
        q.validate().map_err(|_| "path")
    }
    pub(super) fn smart_playlists(&mut self, data: &Data) -> Result<()> {
        for p in &data.playlists {
            let Some(raw) = p.query.as_ref() else {
                continue;
            };
            let mut query = crate::playlist::decode_query(raw).map_err(|_| invalid())?;
            match self.remap_query(&mut query) {
                Ok(()) => {
                    self.queries
                        .insert(p.id, crate::playlist::encode_query(&query)?);
                }
                Err(reason) => self.skipped.push((p.name.clone(), reason)),
            }
        }
        Ok(())
    }
}
