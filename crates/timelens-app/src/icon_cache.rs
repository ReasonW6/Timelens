//! The application icons in memory, each with the sizes it is drawn at.

use slint::Image;
use std::{
    collections::VecDeque,
    hash::{Hash, Hasher},
};

pub(crate) const ICON_CACHE_BYTES: usize = 12 * 1024 * 1024;
/// What an icon is reduced to where there is no room for more: still enough for
/// a list at usual scales.
const SMALL: u32 = 48;

struct Icon {
    source: Image,
    fingerprint: Option<u64>,
    /// The applications with this icon. Without any, it is only a source that a
    /// view still draws from.
    aliases: Vec<String>,
    sizes: Vec<(u32, Image)>,
}

/// Originals and DPI variants share one budget. An application never loses its
/// icon to another one: the page drawing both would have them read in turns for
/// ever. Those used longest ago give up their variants, then their detail.
pub(crate) struct IconCache {
    /// The one used last first.
    icons: VecDeque<Icon>,
    budget: usize,
}

impl Default for IconCache {
    fn default() -> Self {
        Self {
            icons: VecDeque::new(),
            budget: ICON_CACHE_BYTES,
        }
    }
}

fn bytes(image: &Image) -> usize {
    let size = image.size();
    size.width as usize * size.height as usize * 4
}

fn fingerprint(image: &Image) -> Option<u64> {
    let pixels = image.to_rgba8_premultiplied()?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    pixels.width().hash(&mut hash);
    pixels.height().hash(&mut hash);
    pixels.as_bytes().hash(&mut hash);
    Some(hash.finish())
}

impl Icon {
    fn bytes(&self) -> usize {
        bytes(&self.source)
            + self
                .sizes
                .iter()
                .filter(|(_, image)| *image != self.source)
                .map(|(_, image)| bytes(image))
                .sum::<usize>()
    }

    /// Reduces the icon itself, unless it is small already.
    fn shrink(&mut self) {
        let size = self.source.size();
        if size.width.max(size.height) <= SMALL {
            return;
        }
        if let Some(pixels) = self.source.to_rgba8_premultiplied() {
            self.source =
                Image::from_rgba8_premultiplied(crate::app_icon::scaled_to(&pixels, SMALL));
            self.fingerprint = fingerprint(&self.source);
        }
    }
}

impl IconCache {
    pub(crate) fn used_bytes(&self) -> usize {
        self.icons.iter().map(Icon::bytes).sum()
    }

    fn enforce(&mut self) {
        let mut used = self.used_bytes();
        if used <= self.budget {
            return;
        }
        self.icons.retain(|icon| !icon.aliases.is_empty());
        used = self.used_bytes();
        let give_ups: [fn(&mut Icon); 2] = [|icon| icon.sizes.clear(), Icon::shrink];
        for give_up in give_ups {
            for icon in self.icons.iter_mut().rev() {
                if used <= self.budget {
                    return;
                }
                let before = icon.bytes();
                give_up(icon);
                used = used - before + icon.bytes();
            }
        }
    }

    /// Takes the icon to the front, as the one used last.
    fn touch(&mut self, index: usize) -> &mut Icon {
        let icon = self.icons.remove(index).expect("an icon's own index");
        self.icons.push_front(icon);
        &mut self.icons[0]
    }

    fn index_of(&self, identity: &str) -> Option<usize> {
        self.icons
            .iter()
            .position(|icon| icon.aliases.iter().any(|alias| alias == identity))
    }

    pub(crate) fn get(&mut self, identity: &str) -> Option<Image> {
        let index = self.index_of(identity)?;
        Some(self.touch(index).source.clone())
    }

    /// Keeps the application's icon, one for all that look the same. Returns
    /// whether it differs from the one it had.
    pub(crate) fn insert(&mut self, identity: &str, image: Image) -> bool {
        let key = fingerprint(&image);
        let same = self.icons.iter().position(|icon| {
            key.is_some()
                && icon.fingerprint == key
                && icon
                    .source
                    .to_rgba8_premultiplied()
                    .zip(image.to_rgba8_premultiplied())
                    .is_some_and(|(a, b)| a.width() == b.width() && a.as_bytes() == b.as_bytes())
        });
        let had = self.index_of(identity);
        if had.is_some() && had == same {
            return false;
        }
        // The views may draw from what it had for a moment longer.
        if let Some(had) = had {
            self.icons[had].aliases.retain(|alias| alias != identity);
        }
        match same {
            Some(index) => self.touch(index).aliases.push(identity.to_owned()),
            None => self.icons.push_front(Icon {
                source: image,
                fingerprint: key,
                aliases: vec![identity.to_owned()],
                sizes: Vec::new(),
            }),
        }
        self.enforce();
        true
    }

    pub(crate) fn get_size(&mut self, source: &Image, size: u32) -> Option<Image> {
        let index = self.icons.iter().position(|icon| icon.source == *source)?;
        self.touch(index)
            .sizes
            .iter()
            .find(|(pixels, _)| *pixels == size)
            .map(|(_, image)| image.clone())
    }

    pub(crate) fn insert_size(&mut self, source: Image, size: u32, image: Image) {
        let icon = match self.icons.iter().position(|icon| icon.source == source) {
            Some(index) => self.touch(index),
            None => {
                self.icons.push_front(Icon {
                    fingerprint: fingerprint(&source),
                    source,
                    aliases: Vec::new(),
                    sizes: Vec::new(),
                });
                &mut self.icons[0]
            }
        };
        if !icon.sizes.iter().any(|(pixels, _)| *pixels == size) {
            icon.sizes.push((size, image));
        }
        self.enforce();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::{Rgba8Pixel, SharedPixelBuffer};
    fn image(size: u32, red: u8) -> Image {
        let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
        pixels.make_mut_slice().fill(Rgba8Pixel {
            r: red,
            g: 0,
            b: 0,
            a: 255,
        });
        Image::from_rgba8(pixels)
    }

    #[test]
    fn a_full_cache_gives_up_variants_then_detail_but_no_application() {
        let whole = 64 * 64 * 4;
        let small = (SMALL * SMALL * 4) as usize;
        let mut cache = IconCache {
            budget: 2 * whole + small,
            ..Default::default()
        };
        cache.insert("first", image(64, 10));
        cache.insert("second", image(64, 20));
        let first = cache.get("first").unwrap();
        cache.insert_size(first.clone(), 16, image(16, 10));
        assert!(cache.get_size(&first, 16).is_some());
        // Room for the third once the variant is gone and the icon used longest
        // ago is smaller.
        cache.insert("third", image(64, 30));
        assert_eq!(cache.used_bytes(), cache.budget);
        assert!(cache.get_size(&first, 16).is_none());
        assert_eq!(cache.get("first").unwrap().size().width, 64);
        assert_eq!(cache.get("third").unwrap().size().width, 64);
        assert_eq!(cache.get("second").unwrap().size().width, SMALL);
        // Reading it again puts it back in full.
        assert!(cache.insert("second", image(64, 20)));
        assert_eq!(cache.get("second").unwrap().size().width, 64);
    }

    #[test]
    fn identical_rasters_are_kept_once_and_only_a_different_icon_counts_as_one() {
        let mut cache = IconCache::default();
        assert!(cache.insert("one", image(32, 10)));
        assert!(cache.insert("two", image(32, 10)));
        assert_eq!(cache.get("one"), cache.get("two"));
        assert_eq!(cache.used_bytes(), 32 * 32 * 4);
        assert!(!cache.insert("one", image(32, 10)));
        assert!(cache.insert("one", image(32, 90)));
        assert_ne!(cache.get("one"), cache.get("two"));
        // Hundreds of applications keep theirs.
        for index in 0..=255 {
            cache.insert(&format!("app{index}"), image(144, index));
        }
        assert!((0..=255).all(|index| cache.get(&format!("app{index}")).is_some()));
        assert!(cache.used_bytes() <= ICON_CACHE_BYTES);
    }
}
