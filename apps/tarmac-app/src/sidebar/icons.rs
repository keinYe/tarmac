use std::borrow::Cow;

use gpui::{AssetSource, Hsla, SharedString, div, img, prelude::*, px, svg};

use super::model::Brand;
use crate::theme;

pub(crate) const BRANCH: &str = "icons/branch.svg";
pub(crate) const FOLDER: &str = "icons/folder.svg";
pub(crate) const FOLDER_OPEN: &str = "icons/folder-open.svg";
pub(crate) const FILE: &str = "icons/file.svg";
pub(crate) const WIN_MIN: &str = "icons/win-min.svg";
pub(crate) const WIN_MAX: &str = "icons/win-max.svg";
pub(crate) const WIN_RESTORE: &str = "icons/win-restore.svg";
pub(crate) const WIN_CLOSE: &str = "icons/win-close.svg";

// Embed the sidebar and titlebar artwork so it is available in every package.
const ICONS: &[(&str, &[u8])] = &[
    (BRANCH, include_bytes!("../../assets/icons/branch.svg")),
    (FOLDER, include_bytes!("../../assets/icons/folder.svg")),
    (
        FOLDER_OPEN,
        include_bytes!("../../assets/icons/folder-open.svg"),
    ),
    (FILE, include_bytes!("../../assets/icons/file.svg")),
    (WIN_MIN, include_bytes!("../../assets/icons/win-min.svg")),
    (WIN_MAX, include_bytes!("../../assets/icons/win-max.svg")),
    (
        WIN_RESTORE,
        include_bytes!("../../assets/icons/win-restore.svg"),
    ),
    (
        WIN_CLOSE,
        include_bytes!("../../assets/icons/win-close.svg"),
    ),
    (
        brand_path(Brand::Claude),
        include_bytes!("../../assets/icons/claude.svg"),
    ),
    (
        brand_path(Brand::Codex),
        include_bytes!("../../assets/icons/codex.svg"),
    ),
    (
        brand_path(Brand::Kimi),
        include_bytes!("../../assets/icons/kimi.svg"),
    ),
    (
        brand_path(Brand::Agy),
        include_bytes!("../../assets/icons/antigravity.svg"),
    ),
    (
        brand_path(Brand::Shell),
        include_bytes!("../../assets/icons/shell.svg"),
    ),
];

pub(crate) struct IconAssets;

impl AssetSource for IconAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(ICONS
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}

const fn brand_path(brand: Brand) -> &'static str {
    match brand {
        Brand::Claude => "icons/claude.svg",
        Brand::Codex => "icons/codex.svg",
        Brand::Kimi => "icons/kimi.svg",
        Brand::Agy => "icons/antigravity.svg",
        Brand::Shell => "icons/shell.svg",
    }
}

pub(super) fn brand_badge(brand: Brand, color: u32, background: Hsla, muted: bool) -> gpui::Div {
    let path = brand_path(brand);
    let icon = if !muted && matches!(brand, Brand::Kimi | Brand::Agy) {
        img(path).size(px(16.0)).into_any_element()
    } else {
        svg()
            .path(path)
            .size(px(16.0))
            .text_color(theme::color(color))
            .into_any_element()
    };
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(18.0))
        .flex_shrink_0()
        .rounded(px(5.0))
        .bg(background)
        .child(icon)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::SvgRenderer;

    use super::*;

    #[test]
    fn sidebar_icons_are_embedded_and_render_visible_artwork() {
        let assets = Arc::new(IconAssets);
        let renderer = SvgRenderer::new(assets.clone());
        for &(path, _) in ICONS {
            let bytes = assets.load(path).unwrap().expect(path);
            let image = renderer.render_single_frame(&bytes, 1.0).expect(path);
            let (pixels, _) = image.as_bytes(0).expect(path).as_chunks::<4>();
            assert!(pixels.iter().any(|pixel| pixel[3] > 0), "{path}");
            if [brand_path(Brand::Kimi), brand_path(Brand::Agy)].contains(&path) {
                assert!(
                    pixels
                        .iter()
                        .any(|pixel| pixel[3] > 0 && pixel[0] != pixel[2]),
                    "{path} lost its color"
                );
            }
        }
    }
}
