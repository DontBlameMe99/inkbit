# Inkbit

![Inkbit](assets/inkbit-thumbnail.webp)

Inkbit shows a small note glyph in the Noctalia bar while a note holds text.
The glyph color says what the note looks like right now.

## Plugin

| Field | Value |
| --- | --- |
| ID | `dontblameme/inkbit` |
| Entries | Bar widget: `widget` |

## Requirements

Noctalia with plugin API 48 or newer. The plugin logic runs in a small prebuilt
helper binary next to `plugin.toml`.

## Bar widget

Add `dontblameme/inkbit:widget` to a bar and pick a note in Settings → Plugins
→ Inkbit.

| Color | Meaning |
| --- | --- |
| Primary | The note has text. |
| Muted gray | The note exists but is empty. |
| Error | The file or the watched heading is missing. |

With **Hide when empty** on, the widget leaves the bar while the note is empty.
Otherwise it stays in place in the muted color, so the bar never reflows.

Click the widget to run the **Open command** with the note path appended. It
defaults to `xdg-open`; use `kitty -e nvim` or similar for a terminal editor.
Hovering shows the file name, its state, the watched heading, and the click
action.

## Settings

| Setting | What it does |
| --- | --- |
| Note | The file to watch. Any file works. |
| Heading | Watch only this heading. Empty watches the whole file. |
| Open command | Command run on click, with the note path appended. Defaults to `xdg-open`. |
| Content color | Dropdown for the color while the note has text. Defaults to `primary`. |
| Empty color | Dropdown for the color while the note is empty. Defaults to `on_surface_variant`. |
| Error color | Dropdown for the color when the file or heading is missing. Defaults to `error`. |
| Icon | Any Tabler or Nerd Font glyph. Defaults to `note`. |
| Hide when empty | Hide the icon instead of showing it in the muted gray. |

## Heading watching

Type the heading text in the widget's **Heading** setting. A leading `#` or `=`
is accepted and ignored, so `## Todo` and `Todo` watch the same heading.

Only Markdown (`.md`, `.markdown`) and Typst (`.typ`) files have headings. Text
under the chosen heading counts, including nested subheadings, until the next
heading of the same or a higher level. A heading with no body reads as empty.

A heading that is not in the file, was removed, or is set on a plain file reads
as the error color. It does not fall back to the whole file. Matching is
case-insensitive, and the first matching heading wins.

## Usage

Add the widget to a bar, pick a note, and optionally type a heading. Click the
glyph to open the note. The color shows whether the note has content, is empty,
or the watched heading is missing.

## Performance

The helper watches the note's directory with inotify. Nothing wakes while the
note is unchanged, and the bar only redraws when the state changes.

Inkbit is licensed under GPL-3.0-or-later, matching noctalia-rs.
