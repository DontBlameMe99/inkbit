# Inkbit

Inkbit is a minimal timer plugin for Noctalia, written in Rust with
[noctalia-rs](https://github.com/lumi673/noctalia-rs). It puts an indicator in
the bar when a note has specific content, and it should feel obvious to use.

## Things Without Compromise

### Performance

Lots of plugins have gotten bogged down with bad tech decisions and "slop". We
have not, and we're proud of how light Inkbit is. A timer lives in the bar and
runs all day, so it must cost almost nothing while it counts down. We regularly
audit for performance regressions, often caused by redrawing an indicator that
did not change, waking the service more often than the text on screen changes,
and slow rendering of the panel. Make sure all changes are considerate of
performance impact. The render caches, `redraw`, and the `schedule.rs` modules
exist for this reason: do not bypass them.

### Generated Output Is Never Edited

`inkbit/` is the directory Noctalia loads, and `emit` owns all of it. Metadata
and settings live in `noctalia.toml` and `catalog.toml`. Change the source and
regenerate. A hand edit under `inkbit/` is a bug.

## A Note from DontBlameMe

I like ambitious ideas, simple systems, and software that feels obvious. Do not
preserve complexity just because it already exists. Do not introduce machinery
because it looks architecturally impressive. Understand the real constraint,
then fight for the smallest model that makes the correct behavior unsurprising.

Channel both "measure twice, cut once" and "YAGNI". Fight scope creep. Try to
honor the dev's intent in both a minimal and realistic fashion.

The rest of this document is meant to help you navigate the codebase and make
changes effectively. Think of these instructions less as "hard rules", more as
"good defaults". The developer's preferences should be able to override anything
here.

## A Small Glossary

We need to be on the same page with terminology. When communicating, use this
language:

- **You** means the agent reading this file and changing Inkbit.
- **We, us, and maintainers** mean DontBlameMe and the people building Inkbit.
  These are who you are talking to now.
- **User** means the person using Inkbit in their Noctalia shell.
- **Noctalia** means the shell that loads the plugin and hosts its entries.
- **Note** means the file which the user is watching.
- **Emit** means regenerating the `inkbit/` directory from the source.
- **Scenario** means a JSON parity script which drives the real shell.

## Documentation

Read the relevant files only when you need them:

- `docs/*` - These hold only information that is not self-explanatory or
  discoverable in the repository.

### Rules

`docs/` is for humans, not agent memory. Do not create or edit files there
unless the task explicitly asks for it. You may suggest adding something to the
docs if you see value and ask the user to approve.

Never add:

- Notes, summaries, or write-ups of work you did.
- Changelogs, migration notes, or design-decision logs.
- Benchmark results, measurements, or verification notes.
- Anything describing how the code used to behave.

If a fact matters, put it where it can't go stale:

- Invariants and constraints: a code comment next to the code, or a test.
- Why a change was made: the commit message or PR description.

If a behavior change makes an existing doc line wrong, fix or delete that line
in the same change. Never append a section about the change. Do not create new
doc files.

## Ground Rules

- Prefer simple approaches and small changes.
- `src/` is one module per concern, and a module becomes a directory once it
  outgrows a screenful. Put new code with the module that owns the concern.
  Tests sit next to the code they exercise.
- `noctalia.toml` and `catalog.toml` are the source of metadata and settings.
  `inkbit/plugin.toml` and `catalog.toml` must match. Keep the license in
  `catalog.toml` and the workspace in sync.
- When anything will become public, be it screenshots, GIFs in PRs, or other
  sources of media, **always** use fabricated demo timers.

## Verification

Scenarios drive the real shell on a private headless compositor. Each run is a
fresh private shell, so never use the user's running session to check your work.

### Predefined scenarios

- `scenarios/content.json` covers a heading with text.
- `scenarios/empty.json` covers an empty heading.
- `scenarios/missing-heading.json` covers a heading that is not in the note.
- `scenarios/hidden.json` covers hide when empty.
- `scenarios/whole-file.json` covers a plain file with no heading.

`cargo test --test parity -- --ignored` runs all of them. The parity test writes
the note fixtures and replaces `{{note}}` before each run.

### Custom scenarios

When a predefined scenario does not match the behavior, or you want to double
check it step by step, write your own under `target/` and run it the same way:

```sh
noctalia-harness parity my-scenario.json --out target/parity/my-case --trace target/parity/my-case.trace.json
```

Start small, add one step at a time, and read the trace between runs. It holds
every command, its status, and the raw data each `expect` read. Delete the
scenario when done.

A scenario is JSON steps. `noctalia-harness init <plugin-dir>` writes a starter
and `noctalia-harness schema` prints the step schema. `shot` steps are the only
thing that writes PNGs, so omit them for behavior-only runs and add them for PR
images.

The harness needs `umbriel`, `noctalia`, `grim`, `dbus-run-session`, and
`noctalia-harness` on `PATH`. The dev shell provides `noctalia-harness`, built
from the pinned `noctalia-rs` input. Without the shell, `nix build .#harness`
writes the same binary to `./result/bin/noctalia-harness`.

## Pull Requests

- Any pull request that changes code must show the result. When the change is
  visible, embed two images in the PR description: a **Before** screenshot and
  an **After** screenshot. Label both images so reviewers know which is which.
- Motion or timing needs a short video.
- Upload PR evidence to GitHub. Never commit PR-only screenshots or assets.

## Response Rules

Never report a visual change as fixed without a screenshot of that exact state.
