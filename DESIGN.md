# Design System: AmericasM (Design #2: Flat Industrial Catalog)

**Binding Rule (User-Pinned):** **ZERO CSS gradients** (`linear-gradient`, `radial-gradient`, `conic-gradient`) and **ZERO neon glow/colored `box-shadow` halos** anywhere across web panels, server directory, NUI, or in-game D3D12 UI. Every surface, card, sidebar, input, and button is a crisp flat solid fill separated by deliberate lightness steps and razor-sharp `1px` borders.

## Color Tokens

| Token | Hex | RGB (D3D12) | Role |
| :--- | :--- | :--- | :--- |
| `--bg-topbar` | `#171A21` | `(23, 26, 33)` | Global navigation bar, loading backdrop, HUD pill ground |
| `--bg-sidebar` | `#161C24` | `(22, 28, 36)` | Left filter / navigation rail, Creator side dock |
| `--bg-canvas` | `#1B222C` | `(27, 34, 44)` | Main workspace & server catalog ground |
| `--bg-surface` | `#232C39` | `(35, 44, 57)` | Elevated solid cards, featured storefront, modal/table panels |
| `--bg-surface-hover` | `#2A3545` | `(42, 53, 69)` | Hover & active row fill |
| `--bg-inset` | `#11161E` | `(17, 22, 30)` | Inputs, search boxes, live console, ping/tag wells |
| `--border` | `#2E3A4B` | `(46, 58, 75)` | Primary `1px` structural border |
| `--border-subtle` | `#232C3A` | `(35, 44, 58)` | Table row & list dividers |
| `--text-primary` | `#F0F4F8` | `(240, 244, 248)` | Headings, server titles, active nav text |
| `--text-secondary` | `#9AB0C4` | `(154, 176, 196)` | Metadata, descriptions, inactive tabs |
| `--text-muted` | `#6B7E91` | `(107, 126, 145)` | Placeholders, timestamps, secondary labels |
| `--accent-play` | `#4C7A17` | `(76, 122, 23)` | Primary launch / connect / save CTA fill, always with `--text-primary` text (4.6:1, WCAG AA). `hover: #3F6513`, `pressed: #375811`: both go darker so the label stays above 4.5:1 |
| `--accent-brand` | `#5B8E1C` | `(91, 142, 28)` | Logo peak fold, progress fills, loading-screen default accent. Graphics only: text on it is 3.6:1 |
| `--accent-blue` | `#4CA3E8` | `(76, 163, 232)` | Active tab underline, checkboxes, featured label, focus ring |
| `--status-ok` | `#38B261` | `(56, 178, 97)` | Online dot, low ping, healthy capacity bar, Cash HUD |
| `--status-warn` | `#E0A326` | `(224, 163, 38)` | High capacity, Whitelist badge, warning status |
| `--status-danger` | `#D94444` | `(217, 68, 68)` | Ban / stop / revoke / error status |

## Typography & Layout Discipline

- **Strict CSP Self-Hosted Fonts:** `"Segoe UI", system-ui, -apple-system, BlinkMacSystemFont, sans-serif` for UI; `ui-monospace, "Cascadia Code", Consolas, monospace` with `font-variant-numeric: tabular-nums` for player counts, pings, tick rates, balances, IPs, and console output.
- **Hierarchy:** Tight bold headings (`font-weight: 700; letter-spacing: -0.015em`), crisp uppercase micro-labels (`11px`, `0.06em` tracking) ONLY for column headers and filter categories.
- **Elevation & Radii:** Crisp `1px` borders only (NO drop-shadow glows); `4px` radii on buttons/inputs/tags, `6px` radii on cards and panels.
- **Imagery:** Featured server showcase and catalog server cards use bundled daylight AmericasM world `.jpg` screenshots served from `'self'` (`/assets/*.jpg`) instead of CSS gradient placeholders.
- **In-Game Opacity Rule:** Startup Server Browser and Custom Loading Screen MUST render a **100% opaque (`alpha = 255`)** full-viewport `#171A21` / `#1B222C` backdrop so underlying engine prompts (`CONTROLLER DISCONNECTED`, etc.) NEVER bleed through.
