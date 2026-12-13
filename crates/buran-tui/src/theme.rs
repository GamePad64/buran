//! Theme resolution: the `[tui] theme` config key maps to a ratcn preset.
//!
//! ratcn presets carry display names ("Tokyo Night"), but a config key
//! wants a stable slug: lowercase, spaces and hyphens folded to
//! underscores (`tokyo_night`). Matching is on the slug, case-insensitive;
//! unknown names are a startup error listing every valid slug, not a
//! silent fallback — a typo should be loud.

use ratcn::Theme;

/// The config-facing slug of a preset display name: lowercase, spaces
/// and hyphens become underscores.
fn slug(name: &str) -> String {
    name.to_lowercase().replace([' ', '-'], "_")
}

/// Resolves the configured theme name to a preset. `None` (no `[tui]`
/// section, or no `theme` key) selects the runtime default
/// (`default`, slug of the runtime-default dark preset); a known slug
/// selects that preset; anything else is
/// an error whose message lists every valid slug.
pub fn resolve_theme(name: Option<&str>) -> Result<Theme, String> {
    let Some(name) = name else {
        return Ok(Theme::default_dark());
    };
    let wanted = slug(name);
    Theme::presets()
        .iter()
        .find(|preset| slug(preset.name) == wanted)
        .copied()
        .ok_or_else(|| {
            let valid: Vec<String> = Theme::presets().iter().map(|p| slug(p.name)).collect();
            format!("unknown tui theme `{name}` (valid: {})", valid.join(", "))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_is_default_dark() {
        assert_eq!(resolve_theme(None).unwrap().name, "Default");
    }

    #[test]
    fn known_preset_resolves_by_slug() {
        assert_eq!(
            resolve_theme(Some("catppuccin")).unwrap().name,
            "Catppuccin"
        );
        // Case and hyphen/underscore variants of the same slug.
        assert_eq!(
            resolve_theme(Some("Tokyo_Night")).unwrap().name,
            "Tokyo Night"
        );
        assert_eq!(
            resolve_theme(Some("tokyo-night")).unwrap().name,
            "Tokyo Night"
        );
    }

    #[test]
    fn unknown_theme_name_is_an_error() {
        let err = resolve_theme(Some("nope")).unwrap_err();
        // The error must teach the fix: it names a valid slug and the
        // bad input, and startup fails instead of falling back.
        assert!(err.contains("catppuccin"));
        assert!(err.contains("nope"));
    }
}
