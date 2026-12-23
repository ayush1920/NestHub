# Design System: NestHub Media Workbench (Neutral Carbon)

## 1. Visual Theme & Atmosphere
A utilitarian, precision-engineered dark studio workbench inspired by Linear and VS Code, built for technical media operators managing concurrent HLS streams, Aria2 transfers, and server file hierarchies across desktop and iOS Safari.
- **Density:** Cockpit Balanced (7 / 10) — dense enough to scan transfers and files rapidly without visual overload.
- **Variance:** Disciplined Structural (3 / 10) — locked grids, shared baselines, and uniform control heights across every view.
- **Motion:** Fluid Restrained (3 / 10) — crisp opacity/color feedback on interactive state changes; zero layout bounce, zero jumping highlights during live updates.
- **Zero Blue Tint:** Strictly neutral monochrome carbon surfaces (`R = G = B` on every background, surface, border, and neutral text token). No slate, navy, or indigo-tinted dark mode.

## 2. Color Palette & Roles
- **Void Carbon (`#050505`)** — Primary canvas background (never pure `#000000`).
- **Surface Carbon (`#0A0A0A`)** — Outer panels, cards, header, and footer surfaces.
- **Recessed Carbon (`#111111`)** — Inputs, search fields, dropdown triggers, table headers, and segmented control tracks.
- **Elevated Carbon (`#171717`)** — Hovered rows, active dialogs, popovers, and custom dropdown listboxes.
- **Active Carbon (`#222222`)** — Active segmented tabs, selected listbox options, and tactile press feedback.
- **Subtle Hairline (`#1F1F1F`)** — Default `1px` structural border separating planes without drop shadows.
- **Strong Hairline (`#303030`)** — Hover borders, open overlays, and modal outlines.
- **Crisp Ink (`#F5F5F5`)** — Primary headings, filenames, and active labels.
- **Secondary Ink (`#A1A1A1`)** — Metadata, descriptions, labels, and inactive controls.
- **Muted Ink (`#828282`)** — Tertiary timestamps, placeholders, and structural dividers (calibrated for >= 4.5:1 contrast on `#0A0A0A`).
- **Emerald Accent (`#10A37F`)** — Single calibrated accent (with `#19C37D` hover/bright highlight and `#6EE7B7` high-contrast tint text). Reserved strictly for primary actions, active connection indicators, live status dot, progress fills, and focus rings.
- **Accent Ink (`#050505`)** — High-contrast foreground text on solid Emerald buttons.
- **Semantic Status Only:** Amber (`#F59E0B`) for paused/muxing/reconnecting; Crimson (`#EF4444` / `#FCA5A5`) for failed/destructive actions.

## 3. Typography Rules
- **Headlines & UI Sans:** `Geist` (`'Geist', -apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif`) — tight tracking (`-0.02em`) on headings (`600` weight), calm `400`/`500` weight on controls. `Inter` is intentionally excluded.
- **Monospace Telemetry & Data:** `JetBrains Mono` (`'JetBrains Mono', ui-monospace, SFMono-Regular, Menlo, monospace`) with `font-variant-numeric: tabular-nums` on all byte counts, speeds, percentages, connection multipliers, dates, URLs, and hashes so live ticks never cause horizontal jitter.
- **Hierarchy Cap:** Compact studio headings (`16px` panel headers, `14px` card titles, `13px` controls, `11px` uppercase monospace column headers).

## 4. Uniform Geometry & Component Stylings
- **Strict Control Heights:**
  - Desktop standard controls: `36px` (`--control-h: 2.25rem`) for EVERY text input, URL input, search input, custom dropdown trigger, primary button, secondary button, toolbar button, header utility button, and segmented tab track.
  - Inline row controls: `30px` (`--control-h-sm: 1.875rem`) for action buttons and compact connection dropdowns inside queue cards and table rows.
  - Touch (`pointer: coarse`): `44px` (`2.75rem`) standard controls, `36px` (`2.25rem`) inline row controls, `16px` input font size to prevent iOS Safari auto-zoom.
- **Strict Radius Hierarchy (3 Values Only):**
  - `6px` (`--radius-control`) — ALL buttons, inputs, dropdown triggers, chips, segmented items, and checkboxes.
  - `8px` (`--radius-card`) — Inner cards, dropdown listboxes, popovers, inspector boxes, and stacked mobile table cards.
  - `10px` (`--radius-panel`) — Outer section panels and `<dialog>` containers.
  - `9999px` — Reserved solely for tiny status dots and `4px` progress tracks.
- **Custom Ground-Up Dropdowns (`role="combobox"` + `role="listbox"`):** Zero native browser `<select>` popups anywhere. Elevated Carbon (`#171717`) top-layer listbox with `1px solid #303030`, emerald checkmark indicator, viewport-aware flip positioning, full keyboard navigation (`Arrow`, `Home`, `End`, `Enter`, `Space`, `Escape`), click-outside close, and scroll/SSE persistence.
- **Buttons:** Flat surfaces, tactile press state, zero neon glow. Destructive actions visually separated with subtle spacing buffer (Nielsen #5 Error Prevention). Copy actions use compact icon buttons with transient checkmark feedback.
- **Cards & Tables:** Fixed column proportions on desktop with extension-preserving filename truncation (`filename-wrap`). Compact single-row alignment even when a folder has 1 item. Collapses into structured two-zone cards on containers under `720px`.
- **Keyed Live Updates:** Every queue card, Aria2 task card, file row, and library row uses stable keyed in-place DOM patching so live SSE/poll updates never wipe `:hover`, `:active`, `:focus`, or open dropdown state.

## 5. Layout Principles & 10 Usability Heuristics
- **Containment:** Centered `1200px` (`75rem`) max-width shell on desktop prevents toolbars and buttons from drifting apart on ultrawide monitors.
- **Header Discipline:** Single-row `52px` sticky header (`< 7%` viewport height). On mobile (`< 768px`), secondary utilities collapse into a native `popover="auto"` menu drawer and the 3-tab switcher (`Workbench` · `Files` · `AriaNG`) sits in clean full-width flow directly beneath.
- **Scroll Isolation & Footer Safety:** Scrollable queues and Aria2 task lists strictly enforce `overflow-y: auto; overscroll-behavior: contain; min-block-size: 0;` so rows never spill over the static footer.
- **Zero Layout Shift:** Tabular numbers, fixed status badge widths, and locked button coordinates across every job state.

## 6. Anti-Patterns (Banned)
- No bluish, navy, slate, or indigo dark mode surfaces.
- No gradients, mesh lighting, glass blurs on inner cards, or neon outer glows.
- No emojis anywhere in UI chrome.
- No `Inter` font or generic serif fonts.
- No pure `#000000` canvas.
- No native Windows/browser `<select>` popups.
- No `"split"` or `"single"` suffix on connection labels (`1x`, `4x`, `8x`, `16x`, `32x` only).
- No verbose `"Copy SHA-256"` / `"Copy Link"` button sprawl where compact icon buttons suffice.
- No full `innerHTML` / `textContent = ''` wipes on live SSE or poll intervals.
- No invented metrics or marketing copy.
