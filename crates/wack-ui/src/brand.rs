//! Model provider brand marks: WackCore's logos, resolved names and SVG text, adapted to GPUI.
//!
//! WackCore owns the `Brand` set, model/connection matching and SVG artwork. This module only:
//! - maps `Appearance` to WackCore's `Ground` and serves each SVG under a deterministic GPUI
//!   asset key derived from `Brand::ALL`;
//! - draws ink marks (`Brand::is_ink`) as alpha masks tinted with `theme.text`, and full-colour
//!   marks through `gpui::img`, desaturated in `Mono`;
//! - keeps WackCode's Model/Connection/Resolved conveniences.
//!
//! Generated keys are relative paths and cache identities within one compiled binary, not
//! persistent identifiers. `Assets::list` enumerates them from `Brand::ALL`, so a new WackCore
//! brand needs no second table here. Unrecognised models return `None` and draw nothing.

use gpui::{AnyElement, ObjectFit, Pixels, Styled, StyledImage, img, prelude::*, svg};
use wack_core::{Connection, Model, Resolved, ThemeName};
pub use wackcore_logos::{Brand, resolve};
use wackcore_logos::Ground as LogoGround;

use crate::theme::{Appearance, Theme};

fn ground(appearance: Appearance) -> LogoGround {
    match appearance {
        Appearance::Light => LogoGround::Light,
        Appearance::Dark => LogoGround::Dark,
    }
}

fn asset_key(brand: Brand, appearance: Appearance) -> String {
    let index = Brand::ALL.iter().position(|candidate| *candidate == brand).expect("WackCore Brand missing from Brand::ALL");
    let ground = match ground(appearance) {
        LogoGround::Light => "light",
        LogoGround::Dark => "dark",
    };
    format!("logos/wackcore/{index}/{ground}.svg")
}

/// Every WackCore logo's GPUI asset key, in display order, both grounds.
pub(crate) fn asset_keys() -> Vec<String> {
    Brand::ALL
        .into_iter()
        .flat_map(|brand| [Appearance::Light, Appearance::Dark].map(|appearance| asset_key(brand, appearance)))
        .collect()
}

/// The SVG for a generated key, or `None` for any other asset path.
pub(crate) fn asset(path: &str) -> Option<&'static [u8]> {
    let rest = path.strip_prefix("logos/wackcore/")?;
    let (index, ground) = rest.split_once('/')?;
    let brand = Brand::ALL.get(index.parse::<usize>().ok()?)?;
    let ground = match ground {
        "light.svg" => LogoGround::Light,
        "dark.svg" => LogoGround::Dark,
        _ => return None,
    };
    Some(brand.svg(ground).as_bytes())
}

/// Draws the brand's logo at `size` points square, bare (no background chip).
pub fn view(brand: Brand, size: Pixels, theme: &Theme) -> AnyElement {
    let path = asset_key(brand, theme.appearance);
    if brand.is_ink() {
        svg()
            .path(path)
            .flex_none()
            .size(size)
            .text_color(theme.text)
            .into_any_element()
    } else {
        let mono = theme.input.theme == ThemeName::Mono;
        img(path)
            .flex_none()
            .size(size)
            .object_fit(ObjectFit::Contain)
            .grayscale(mono)
            .into_any_element()
    }
}

/// Resolves a saved model and its connection.
pub fn resolve_for(model: &Model, connection: &Connection) -> Option<Brand> {
    resolve(&model.id, model.name.as_deref(), &connection.name, &connection.base_url)
}

/// Resolves a chat's resolved model and connection.
pub fn resolve_resolved(resolved: &Resolved) -> Option<Brand> {
    resolve_for(&resolved.model, &resolved.connection)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use gpui::AssetSource;

    use super::*;
    use crate::icon::Assets;

    #[test]
    fn every_brand_loads_from_assets_for_both_grounds() {
        for brand in Brand::ALL {
            for appearance in [Appearance::Light, Appearance::Dark] {
                let key = asset_key(brand, appearance);
                let bytes = Assets.load(&key).unwrap().unwrap_or_else(|| panic!("missing asset {key}"));
                assert_eq!(&bytes[..], brand.svg(ground(appearance)).as_bytes(), "{key}");
                let text = std::str::from_utf8(&bytes).unwrap_or_else(|_| panic!("non-UTF8 asset {key}"));
                assert!(text.starts_with("<svg "), "{key} should start with <svg");
                assert!(text.contains("viewBox="), "{key} missing viewBox");
                assert_eq!(text.contains("currentColor"), brand.is_ink(), "{key}");
            }
        }
    }

    #[test]
    fn asset_keys_are_unique_and_listed() {
        let keys = asset_keys();
        assert_eq!(keys.len(), Brand::ALL.len() * 2);
        let unique: HashSet<&str> = keys.iter().map(String::as_str).collect();
        assert_eq!(unique.len(), keys.len());

        let listed = Assets.list("logos/wackcore/").unwrap();
        for key in &keys {
            assert!(listed.iter().any(|name| name.as_ref() == key), "{key} missing from Assets::list");
            assert!(Assets.load(key).unwrap().is_some(), "{key} should load");
        }
    }

    #[test]
    fn model_connection_and_resolved_helpers_use_core_resolution() {
        let connections = crate::fixtures::connections();
        let claude = &connections[0];
        let qwen = &connections[1];
        assert_eq!(resolve_for(&claude.models[0], claude), Some(Brand::Claude));
        assert_eq!(resolve_for(&qwen.models[0], qwen), Some(Brand::Qwen));

        let custom = Model::new("custom-finetune", None);
        assert_eq!(resolve_for(&custom, qwen), None);
        assert_eq!(resolve("custom-finetune", None, "OpenRouter", "https://openrouter.ai/api/v1"), None);

        let resolved = Resolved { connection: claude.clone(), model: claude.models[0].clone(), effort: wack_core::Reasoning::Medium };
        assert_eq!(resolve_resolved(&resolved), Some(Brand::Claude));
    }
}