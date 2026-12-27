//! Centralized product branding and identity configuration.
//!
//! The current display identity ("BitchPixel") is provisional and may be
//! replaced before public release. All mutable marketing strings live in
//! `CURRENT`, while stable technical identifiers (`TECHNICAL`) preserve native
//! `.rpl` document compatibility, repository paths, and user storage locations
//! until an explicit migration is approved.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductIdentity {
    pub display_name: &'static str,
    pub window_title_suffix: &'static str,
    pub primary_tagline: &'static str,
    pub supporting_tagline: &'static str,
    pub short_description: &'static str,
    pub publisher: &'static str,
    pub installer_product_name: &'static str,
    pub provisional_name: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TechnicalIdentifiers {
    pub repository_slug: &'static str,
    pub project_extension: &'static str,
    pub brush_preset_extension: &'static str,
    pub legacy_data_directory: &'static str,
    pub desktop_executable_stem: &'static str,
    pub android_application_id: &'static str,
}

pub const CURRENT: ProductIdentity = ProductIdentity {
    display_name: "BitchPixel",
    window_title_suffix: "Creative Studio",
    primary_tagline: "No limits. No bullshit.",
    supporting_tagline: "Create without permission.",
    short_description: "Free, accessibility-first digital painting and illustration studio.",
    publisher: "Starry Eyes Media",
    installer_product_name: "BitchPixel (Alpha Testing Candidate)",
    provisional_name: true,
};

pub const TECHNICAL: TechnicalIdentifiers = TechnicalIdentifiers {
    repository_slug: "Rust-Paint-Lab",
    project_extension: "rpl",
    brush_preset_extension: "rplbrush",
    legacy_data_directory: "RustPaintLab",
    desktop_executable_stem: "canvas-demo",
    android_application_id: "com.starryeyesmedia.bitchpixel",
};

pub fn window_title_home() -> String {
    format!("{} — {}", CURRENT.display_name, CURRENT.window_title_suffix)
}

pub fn window_title_document(label: &str, width: u32, height: u32, dirty: bool) -> String {
    format!(
        "{} — {} — {}×{}{}",
        CURRENT.display_name,
        label,
        width,
        height,
        if dirty { " *" } else { "" }
    )
}

pub fn fatal_startup_message(error: &impl std::fmt::Display) -> String {
    format!(
        "{} could not start or continue: {error}",
        CURRENT.display_name
    )
}

pub fn fatal_panic_message(panic: &dyn std::fmt::Debug) -> String {
    format!(
        "{} stopped unexpectedly. Details were written to the application log.\n\n{panic:?}",
        CURRENT.display_name
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutable_identity_and_stable_technical_ids_remain_separated() {
        assert!(!CURRENT.display_name.is_empty());
        assert_eq!(CURRENT.primary_tagline, "No limits. No bullshit.");
        assert_eq!(CURRENT.supporting_tagline, "Create without permission.");
        assert_eq!(TECHNICAL.repository_slug, "Rust-Paint-Lab");
        assert_eq!(TECHNICAL.project_extension, "rpl");
        assert_eq!(TECHNICAL.brush_preset_extension, "rplbrush");
        assert_eq!(TECHNICAL.legacy_data_directory, "RustPaintLab");
        assert_eq!(
            window_title_home(),
            format!("{} — {}", CURRENT.display_name, CURRENT.window_title_suffix)
        );
        assert_eq!(
            window_title_document("Untitled", 1920, 1080, true),
            format!("{} — Untitled — 1920×1080 *", CURRENT.display_name)
        );
        assert_eq!(
            window_title_document("Study", 1024, 1024, false),
            format!("{} — Study — 1024×1024", CURRENT.display_name)
        );
    }
}
