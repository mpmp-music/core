use super::*;
use crate::{
    CoverArt,
    cover::thumbnail::{BUCKETS, decodable_cover},
};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
pub(super) struct Picture {
    pub id: String,
    dimensions: (u32, u32),
    variants: [String; 4],
    // Only the trusted safety: resolver can supply a filesystem location.
    #[serde(skip)]
    local: Option<PathBuf>,
}

impl Picture {
    pub fn collect(
        store: &ArtistImageStore,
        choices: &mut Vec<Choice>,
        safety: Option<&Path>,
    ) -> Result<(Vec<Self>, u32, u32)> {
        Self::collect_with_budget(store, choices, 64 << 20, safety)
    }

    fn collect_with_budget(
        store: &ArtistImageStore,
        choices: &mut Vec<Choice>,
        mut budget: u64,
        safety: Option<&Path>,
    ) -> Result<(Vec<Self>, u32, u32)> {
        let mut pictures = Vec::new();
        let local = safety.map(|dir| ArtistImageStore::custom(dir.to_owned()));
        let mut found = HashSet::new();
        let mut limited = HashSet::new();
        // Sort by metadata, never hold every candidate image in memory.
        let mut sizes: Vec<_> = choices
            .iter()
            .filter(|ch| ch.mode == "custom")
            .filter_map(|ch| ch.custom.as_ref())
            .collect::<HashSet<_>>()
            .into_iter()
            .filter_map(|id| store.backup_size(id).map(|size| (size, id.clone())))
            .collect();
        sizes.sort_unstable();
        for (size, id) in sizes {
            if safety.is_none() && (size > budget || pictures.len() == 4096) {
                limited.insert(id);
                continue;
            }
            let id = &id;
            let Some(dimensions) = store.dimensions(id) else {
                continue;
            };
            let Some(images) = BUCKETS
                .iter()
                .map(|&edge| store.read(id, edge))
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            let images: [CoverArt; 4] = images.try_into().map_err(|_| invalid())?;
            let mut pic = Self {
                id: id.clone(),
                dimensions,
                variants: Default::default(),
                local: safety.map(Path::to_owned),
            };
            if pic.verify(&images, true).is_err() {
                continue;
            }
            if let Some(local) = &local {
                // Store one image at a time, independently of the live store's pruning.
                check(local.write(id, dimensions, &images, None)?)?;
            } else {
                let size = images.iter().map(|a| a.data.len() as u64).sum();
                let Some(remaining) = budget.checked_sub(size) else {
                    limited.insert(id.clone());
                    continue;
                };
                budget = remaining;
                pic.variants = images.map(|art| BASE64_STANDARD.encode(art.data));
            }
            found.insert(id.clone());
            pictures.push(pic);
        }
        let skipped = choices
            .iter()
            .filter(|ch| {
                ch.mode == "custom" && ch.custom.as_ref().is_some_and(|id| limited.contains(id))
            })
            .count();
        let before = choices.len();
        choices.retain(|ch| {
            ch.mode != "custom" || ch.custom.as_ref().is_some_and(|id| found.contains(id))
        });
        Ok((
            pictures,
            (before - choices.len() - skipped) as u32,
            skipped as u32,
        ))
    }
    pub(super) fn bind_local(&mut self, dir: &Path) {
        // Older safety copies used embedded images.
        if self.variants.iter().all(String::is_empty) {
            self.local = Some(dir.to_owned());
        }
    }

    fn decode(&self, verify: bool) -> Result<[CoverArt; 4]> {
        let local = self
            .local
            .as_ref()
            .map(|dir| ArtistImageStore::new(dir.clone()));
        let mut images = Vec::new();
        for (encoded, bucket) in self.variants.iter().zip(BUCKETS) {
            if let Some(store) = &local {
                images.push(store.read(&self.id, bucket).ok_or_else(invalid)?);
            } else {
                check(encoded.len() <= 7 << 20)?;
                let data = BASE64_STANDARD.decode(encoded).map_err(|_| invalid())?;
                let mime = match image::guess_format(&data) {
                    Ok(image::ImageFormat::Png) => "image/png",
                    Ok(image::ImageFormat::Jpeg) => "image/jpeg",
                    _ => return Err(invalid()),
                };
                images.push(CoverArt {
                    mime: mime.into(),
                    data,
                });
            }
        }
        let images = images.try_into().map_err(|_| invalid())?;
        self.verify(&images, verify)?;
        Ok(images)
    }

    fn verify(&self, images: &[CoverArt; 4], verify: bool) -> Result<()> {
        let (w, h) = self.dimensions;
        check((1..=8192).contains(&w) && (1..=8192).contains(&h))?;
        let mut digest = Sha256::new();
        for (art, bucket) in images.iter().zip(BUCKETS) {
            check(art.data.len() <= 5 << 20)?;
            digest.update(Sha256::digest(&art.data));
            if verify {
                let reader = image::ImageReader::new(std::io::Cursor::new(&art.data))
                    .with_guessed_format()?;
                let (x, y) = reader.into_dimensions().map_err(|_| invalid())?;
                check(x.max(y) <= bucket && decodable_cover(art))?;
            }
        }
        check(format!("{:x}", digest.finalize()) == self.id)
    }
    pub fn validate(&self) -> Result<usize> {
        Ok(self.decode(true)?.iter().map(|art| art.data.len()).sum())
    }
    pub fn stage(&self, store: &ArtistImageStore) -> Result<()> {
        check(store.write(&self.id, self.dimensions, &self.decode(false)?, None)?)
    }
}

#[test]
fn photo_budget_keeps_smallest_and_counts_omitted_choices_separately() {
    use crate::cover::thumbnail::prepare_custom_artist_image;
    let home = tempfile::tempdir().unwrap();
    let store = ArtistImageStore::custom(home.path().to_owned());
    let mut sizes = [
        include_bytes!("../../../../../test-data/metadata/artist-square.png").as_slice(),
        include_bytes!("../../../../../test-data/metadata/artist-rect.png").as_slice(),
    ]
    .map(|bytes| {
        let (dimensions, variants) = prepare_custom_artist_image(bytes).unwrap();
        let mut hash = Sha256::new();
        for image in &variants {
            hash.update(Sha256::digest(&image.data));
        }
        let id = format!("{:x}", hash.finalize());
        assert!(store.write(&id, dimensions, &variants, None).unwrap());
        (store.backup_size(&id).unwrap(), id)
    });
    sizes.sort();
    assert!(sizes[0].0 < sizes[1].0);
    let mut choices = sizes
        .iter()
        .rev()
        .map(|(_, id)| {
            serde_json::from_value(
                serde_json::json!({"subject":id,"kind":"person","mode":"custom","custom":id}),
            )
            .unwrap()
        })
        .collect();
    let safety = tempfile::tempdir().unwrap();
    let (photos, missing, limited) =
        Picture::collect_with_budget(&store, &mut choices, 0, Some(safety.path())).unwrap();
    assert_eq!(
        (photos.len(), choices.len(), missing, limited),
        (2, 2, 0, 0)
    );
    assert!(photos.iter().all(|pic| pic.validate().is_ok()));

    let (photos, missing, limited) =
        Picture::collect_with_budget(&store, &mut choices, sizes[0].0, None).unwrap();
    assert_eq!(
        (photos.len(), choices.len(), missing, limited),
        (1, 1, 0, 1)
    );
    assert_eq!(photos[0].id, sizes[0].1);
    assert_eq!(choices[0].custom.as_ref(), Some(&sizes[0].1));
}

impl Data {
    // Pictures are in ascending size order. Each removed entry frees at
    // least the encoded bytes plus its ID, including any count digit growth.
    pub fn trim_export_photos(&mut self, mut excess: u64) {
        let mut removed = HashSet::new();
        while excess > 0
            && let Some(pic) = self.pictures.pop()
        {
            excess =
                excess.saturating_sub(pic.variants.iter().map(|s| s.len() as u64).sum::<u64>());
            removed.insert(pic.id);
        }
        let before = self.choices.len();
        self.choices
            .retain(|ch| ch.custom.as_ref().is_none_or(|id| !removed.contains(id)));
        self.limited_photos += (before - self.choices.len()) as u32;
    }
}
