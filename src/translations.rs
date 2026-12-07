//! User-facing strings, keyed by the ids the manifest reads.

pub const TRANSLATIONS: &[(&str, &str)] = &[
    ("settings.path.label", "Note"),
    (
        "settings.path.description",
        "File to watch. Any file works.",
    ),
    ("settings.heading.label", "Heading"),
    (
        "settings.heading.description",
        "Watch only this heading. Leave empty for the whole file. Markdown and Typst only.",
    ),
    ("settings.open_command.label", "Open command"),
    (
        "settings.open_command.description",
        "Command run on click, with the note path appended. Separate arguments with spaces. Defaults to xdg-open.",
    ),
    ("settings.content_color.label", "Content color"),
    (
        "settings.content_color.description",
        "Glyph color while the note has text.",
    ),
    ("settings.empty_color.label", "Empty color"),
    (
        "settings.empty_color.description",
        "Glyph color while the note is empty.",
    ),
    ("settings.error_color.label", "Error color"),
    (
        "settings.error_color.description",
        "Glyph color when the file or heading is missing.",
    ),
    ("settings.color.primary", "Primary"),
    ("settings.color.secondary", "Secondary"),
    ("settings.color.tertiary", "Tertiary"),
    ("settings.color.error", "Error"),
    ("settings.color.on_surface", "Text"),
    ("settings.color.on_surface_variant", "Muted text"),
    ("settings.glyph.label", "Icon"),
    (
        "settings.glyph.description",
        "Glyph shown in the bar. Its color says whether the note has content.",
    ),
    ("settings.hide_when_empty.label", "Hide when empty"),
    (
        "settings.hide_when_empty.description",
        "Hide the icon instead of showing it in the muted gray.",
    ),
    ("tooltip.content", "Has content"),
    ("tooltip.empty", "Empty"),
    ("tooltip.heading", "Heading"),
    ("tooltip.click", "Click"),
    ("tooltip.open", "Open note"),
    ("tooltip.missing_file", "File not found"),
    ("tooltip.missing_heading", "Heading not found"),
    ("tooltip.not_absolute", "Path must be absolute"),
    ("tooltip.unreadable", "Cannot read file"),
];
