# ADR 0017: Markdown rendering in the TUI

- Status: accepted
- Date: 2026-12-16
- Context: buran-tui streams assistant text over ACP `session/update` and needs to render markdown (headers, lists, code blocks, tables).

## Decision

Render markdown in `buran-tui` with the **`tui-markdown`** crate (ratatui-native, converts markdown to `ratatui::text::Text`).

Rules:

1. **Always set `Options::table_width`** to the message pane width, and re-render on resize. Without it, tables render at natural content width and wide tables are silently clipped by the widget area. With it, cell contents wrap and the table grows taller instead.
2. **Render only completed blocks as markdown.** During SSE streaming, the tail of the stream is shown as plain text; a block is converted to markdown once its syntax is complete (e.g. a closed ``` fence, a closed table). This avoids re-parsing invalid partial markdown every chunk and keeps resize cheap.
3. No horizontal scrolling of tables in v1. Very wide tool-output tables stay raw/plain text. If a need appears later, this is a custom widget on top of `ratatui::table::Table` with a horizontal offset.

## Alternatives considered

- **`termimad`**: mature and good-looking, but writes its own ANSI output, which fights ratatui's style model and resize/scroll handling. Rejected.
- **Hand-rolled `pulldown-cmark` → `Line`/`Span` converter**: full control but weeks of work for tables/nested lists; revisit only if `tui-markdown` proves insufficient.

## Notes

- Table rendering in `tui-markdown` uses Unicode box-drawing borders, terminal display widths (CJK-safe), and alignment from the delimiter row.
- Code block syntax highlighting, if added later, should come via `ratatui-syntect` on top of the same pipeline.

## Addendum: OSC 8 hyperlinks (2026-12-16)

- `tui-markdown` renders links as plain `label (url)` spans; it does not emit OSC 8, and ratatui cannot carry escape sequences in `Span`.
- **Decision:** post-process the rendered `Text` — for each span whose content is a link destination, embed the OSC 8 sequence into buffer cell symbols in 2-character chunks, per the official ratatui `hyperlink` example (workaround for ratatui #902).
- **Scope limit:** this cell-symbol hack is valid only for content-anchored sequences (in practice, OSC 8 only). All other OSC sequences (OSC 52 clipboard, OSC 9 notifications, title changes) must be written directly to stdout outside `terminal.draw()` — embedding them in the buffer would cause re-sends on every diff render and loss on cell clear.
- Known limitation: a wrapped/resize-split URL span breaks the hyperlink for that line (graceful — the URL text remains visible; OSC 8 is supported by iTerm2, kitty, WezTerm, recent GNOME Terminal, Windows Terminal, and ignored elsewhere).

## Open questions

- None.
