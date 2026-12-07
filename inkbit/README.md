# Inkbit

Inkbit is a Noctalia plugin scaffold that renders a configurable text label in
the bar. Replace the text setting with your own widget behavior.

## Plugin

| Field | Value |
| --- | --- |
| ID | `dontblameme/inkbit` |
| Entries | Bar widget: `widget` |

## Requirements

The plugin requires a Noctalia release with plugin API 48 or newer. The plugin
logic runs in a small prebuilt helper binary next to `plugin.toml`.

## Bar widget

Add the `dontblameme/inkbit:widget` widget to a bar. It shows the configured
text. Edit the text in Settings → Plugins → Inkbit.

## Settings

| Setting | What it does |
| --- | --- |
| Text | Text shown in the bar. Defaults to `Inkbit`. |

## Usage

Set the widget text and add the widget to a bar. The plugin redraws when the
text changes and stays idle otherwise.

Inkbit is licensed under GPL-3.0-or-later, matching noctalia-rs.
