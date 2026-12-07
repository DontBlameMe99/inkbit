# Inkbit

Inkbit is a Noctalia plugin that renders an indicator in the bar when a note
contains content.

## Plugin

| Field   | Value                |
| ------- | -------------------- |
| ID      | `dontblameme/inkbit` |
| Entries | Bar widget: `widget` |

## Requirements

The plugin requires a Noctalia release with plugin API 48 or newer. The plugin
logic runs in a small prebuilt helper binary next to `plugin.toml`.

## Bar widget

Add the `dontblameme/inkbit:widget` widget to a bar. It shows the configured
text. Edit the text in Settings → Plugins → Inkbit.

## Settings

| Setting | What it does                                |
| ------- | ------------------------------------------- |
| File    | The file to watch.                          |
| Heading | The optional heading which will be watched. |

## Usage

Set the widget file and add the widget to a bar.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
