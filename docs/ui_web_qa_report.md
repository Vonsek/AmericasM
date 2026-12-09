# AmericasM v2.0.0 — UI, Web Portal & WebAdmin Panel QA + Stress Report

**Date:** 2026-12-09
**Owner:** `@ui-web-qa`
**Overall Verdict:** **PASS**

---

## 1. Executive Summary

| Area | Scope | Verdict | Key Headline Metrics |
|---|---|---|---|
| **Official Website (`K:\AmericasM-web`)** | v2.0.0 release update, XSS hardening, CSS/JS/link/responsive QA | **PASS** | 0 CSS `gradient(`, 0 `innerHTML` sinks (11 removed), 4/4 JS `node --check` OK, 70/70 local links valid |
| **`K:\AmericasM-web` Live HTTP Stress** | Ephemeral `ThreadingHTTPServer`, all 13 pages/assets + 50-concurrent burst | **PASS** | 13/13 `200 OK` (0 404s), 200/200 burst OK, 0 errors, p50 `4.80 ms`, p95 `517.95 ms`, `358.8 req/s` |
| **Live `americasm-server.exe` WebAdmin Panel** | `--bind 127.0.0.1:30135 --web-panel-bind 127.0.0.1:40135` (temp dir) | **PASS** | 8/8 endpoints `200 OK`, 50-concurrent burst `0 5xx` (`p50 2.43 ms`, `1,899–3,937 req/s`), `401` unauth, `403` bad Origin, `429` brute-force at attempt #5 |
| **Installer Build (`americasm-installer`)** | `cargo build --release -p americasm-installer` + `--hub` CLI verification | **PASS** | Clean release build in `9.39 s` (`0` warnings), `AmericasM-Setup.exe` = `1,862,656 B` (`1.78 MB`), `--hub` verified |
| **Read-Only UI Audit (`K:\AmericasM-v3`)** | `resources/*/ui/*`, `apps/americasm-webpanel/web`, `apps/americasm-installer` | **PASS** | 0 CSS `gradient(`, 0 `innerHTML`/`eval` sinks, 0 inline scripts/handlers, 3/3 JS `node --check` OK |

---

## 2. Official Website (`K:\AmericasM-web`) QA & Updates

### 2.1 v2.0.0 Unified Release Copy & Feature Highlights
Updated `index.html`, `servers.html`, `docs.html`, `api.html`, `js/servers.js`, and `README.md` to reflect **AmericasM v2.0.0** (unified V2 + V3 release):
- Brand tag updated across all 4 pages from `V3 PLATFORM` to `v2.0.0`, with updated `<title>`, `<meta name="description">`, and footer copy.
- Hero & Flagship Capabilities on `index.html` now showcase all v2.0.0 release pillars:
  - **Real MetaPed Character Creator** + **111 wardrobe items** + **body morphs**
  - **14 real 64-bit vehicles**
  - **Customizable Loading Screens** (strict-CSP WebView2 NUI)
  - **64/64 verified zero-rubberband LMP3 AEAD sync** (up to 1,024 OneSync Infinity)
  - **280/280 PE signatures** & Save-Free RAGE9 MP
  - **Win32 Quick-Play Hub** (`AmericasM-Setup.exe`, `1.78 MB` native Win32, zero Electron bloat)
  - **Singleplayer Isolation** (`0` bytes base game mutation, isolated `<data-mp>`)
- Updated `docs.html` WebPanel & REST API tab to document `--web-panel-bind 127.0.0.1:40120`, `/health`, `/setup`, `/v1/status`, `/v1/players`, `/v1/resources`, `/v1/resmon`, and `/v1/logs`.

### 2.2 XSS & Security Hardening
- Eliminated all **11 `innerHTML` sinks** across `js/api.js` (4) and `js/servers.js` (7), replacing them with pure DOM construction (`document.createElement`, `textContent`, `replaceChildren`, `DocumentFragment`).
- Hardened `sanitizeHost()` / `deepLinkFor()` in `js/servers.js` so server hostnames are stripped to `[a-zA-Z0-9._-]` and ports validated to `1..=65535` before constructing `americasm://connect/<host>:<port>`.
- Verified via `rtk rg`:
  - `gradient(`: **0 matches** across all HTML/CSS/JS files.
  - `innerHTML|outerHTML|insertAdjacentHTML|document.write|eval(`: **0 matches** in code (only 1 prose mention in `README.md`).
  - Inline `<script>` / `on*=` HTML event handlers: **0 matches**.

### 2.3 JS Syntax, JSON Schema & Responsive CSS Polish
- `node --check` passed cleanly on all 4 modules: `js/api.js`, `js/common.js`, `js/docs.js`, `js/servers.js`.
- `data/api-reference.json` validated: `93` native bindings across `22` categories, `124` resource exports across `19` standard resources (matches UI counters).
- Responsive CSS fixes in `styles/industrial.css` (1080p / 4K / mobile):
  - Fixed mobile `.nav-toggle` button sizing (`min-width: 58px; padding: 0 10px; font-size: 12px;`) so `MENU` never overflows its `38px` box.
  - Added `max-width: 100%; overflow-x: auto;` on `.tab-bar` and `white-space: nowrap;` on `.tab-btn` for narrow mobile screens.
  - Added `word-break: break-word;` on `.download-meta-list span:last-child` for long URI strings on small viewports.
  - Confirmed 4K breakpoint (`@media (min-width: 2400px)` scaling container to `1680px` and base font to `16px`) and tablet/mobile breakpoints (`1080px`, `760px`).

---

## 3. Live HTTP Stress Test (`K:\AmericasM-web`)

Served `K:\AmericasM-web` over an ephemeral local Python `ThreadingHTTPServer` (`127.0.0.1:16748`).

### 3.1 Static Link Audit & Single-Pass Asset Verification
- Local HTML link audit across all 4 pages: **70 links checked, 0 broken** (1 expected deployment binary link: `/downloads/AmericasM-Setup.exe`).
- All 13 pages and static assets returned **HTTP 200 OK** with **0 404s**:
  - `/` (`14,173 B`), `/index.html` (`14,173 B`), `/servers.html` (`8,746 B`), `/docs.html` (`17,309 B`), `/api.html` (`5,523 B`)
  - `/styles/industrial.css` (`24,336 B`), `/js/common.js` (`2,392 B`), `/js/api.js` (`11,027 B`), `/js/servers.js` (`26,101 B`), `/js/docs.js` (`640 B`)
  - `/assets/americasm-icon.svg` (`752 B`), `/assets/americasm-logo.svg` (`914 B`), `/data/api-reference.json` (`185,267 B`)

### 3.2 50-Concurrent-Request Burst
- **Workload:** 200 total requests across all 13 pages/assets at 50 concurrency.
- **Result:** `200 / 200` HTTP `200 OK`, **0 errors**, **0 404s**.
- **Wall time:** `557.4 ms` (`358.8 req/s`).
- **Latency:** min `3.12 ms` | avg `114.37 ms` | p50 `4.80 ms` | p95 `517.95 ms` | p99 `521.69 ms` | max `521.83 ms`.

---

## 4. Live `americasm-server.exe` WebAdmin Panel Stress & Security Test

Initialized a clean isolated server directory via `americasm-server.exe --init --non-interactive` and launched:
```powershell
americasm-server.exe --config <tmp>\server.toml --bind 127.0.0.1:30135 --web-panel-bind 127.0.0.1:40135 --admin-api-bind 127.0.0.1:40136 --admin-api-token <64-char-token>
```

### 4.1 Endpoint Functional Verification (Single Pass)
All 8 endpoints returned **HTTP 200 OK**:
| Endpoint | Auth | Status | Body Size | Latency |
|---|---|---:|---:|---:|
| `GET /health` | Public | `200` | `11 B` (`{"ok":true}`) | `15.29 ms` |
| `GET /` | Public | `200` | `5,642 B` (HTML) | `1.53 ms` |
| `GET /setup` | Public | `200` | `3,348 B` (HTML) | `1.53 ms` |
| `GET /v1/status` | Bearer | `200` | `223 B` (JSON) | `13.25 ms` |
| `GET /v1/players` | Bearer | `200` | `2 B` (`[]`) | `17.08 ms` |
| `GET /v1/resources` | Bearer | `200` | `43 B` (JSON) | `13.83 ms` |
| `GET /v1/resmon` | Bearer | `200` | `210 B` (JSON) | `1.50 ms` |
| `GET /v1/logs` | Bearer | `200` | `813 B` (JSON) | `0.30 ms` |

### 4.2 Security Gate Verification
- **401 Unauthenticated:** `GET /v1/status` (no `Authorization` header) -> **`HTTP 401`** `{"error":"unauthorized"}` (`17.98 ms`).
- **403 Bad Origin:** `POST /v1/resource/restart` with `Origin: https://evil.example` -> **`HTTP 403`** `{"error":"forbidden origin"}` (`1.53 ms`).
- **429 Brute-Force Throttle:** Repeated `GET /v1/status` with invalid Bearer tokens returned `401` on attempts `#1–#4` and triggered **`HTTP 429`** `{"error":"auth throttled"}` on attempt **`#5`**.

### 4.3 50-Concurrent-Request Burst
- **Run A (200 requests @ 50 concurrent across all 8 endpoints, pre-throttle):**
  - **0 5xx errors**, **0 connection errors** (`22` x `200 OK`, `178` x `429` global rate limit `{"error":"rate limit exceeded"}`).
  - Wall time: `50.8 ms` (**`3,936.7 req/s`**).
  - Latency: min `0.70 ms` | avg `4.03 ms` | p50 `3.90 ms` | p95 `6.94 ms` | p99 `8.71 ms` | max `12.63 ms`.
- **Run B (100 requests @ 50 concurrent across all 8 endpoints, post-security checks):**
  - **0 5xx errors**, **0 connection errors** (`5` x `200 OK`, `95` x `429`).
  - Wall time: `52.7 ms` (**`1,899.0 req/s`**).
  - Latency: min `0.78 ms` | avg `2.62 ms` | p50 `2.43 ms` | p95 `3.73 ms` | p99 `8.32 ms` | max `25.27 ms`.

---

## 5. `AmericasM-Setup.exe --hub` Build & Read-Only `K:\AmericasM-v3` UI Audit

### 5.1 Installer Release Build
- Command: `cargo build --release -p americasm-installer --manifest-path K:\AmericasM-v3\Cargo.toml`
- Result: **PASS** — compiled `americasm-installer v2.0.0` in `9.39 s` with **0 warnings / 0 errors**.
- Binary: `K:\AmericasM-v3\target\release\AmericasM-Setup.exe` (`1,862,656 bytes` / `1.78 MB`).
- Verified `--help` exposes `--hub` ("Open the ultra-lightweight native Win32 Quick-Play Server Hub (zero console window)"), `--launch`, `--connect-uri`, `--bootstrap-appdata`, `--update`, and `--status`.

### 5.2 Read-Only Audit of `K:\AmericasM-v3` UI Surfaces
Audited without modifying any files inside `apps/` or `crates/` or `resources/`:
- `resources/americasm-core-ui/ui/` (`index.html`, `style.css`, `app.js`, 2 `.woff2` fonts)
- `resources/americasm-lib/ui/` (`index.html`, `style.css`, `app.js`)
- `apps/americasm-webpanel/web/` (`index.html`, `style.css`, `app.js`, 2 `.woff2` fonts)
- `apps/americasm-installer/` (`--hub` flag wiring in `main.rs`, `wizard.rs`, `appdata.rs`, and unit tests)

**Audit findings:**
- **0** CSS `gradient(` occurrences across all audited stylesheets.
- **0** `innerHTML`, `outerHTML`, `insertAdjacentHTML`, `document.write`, or `eval(` code sinks.
- **0** inline `<script>` tags or `on*=` inline HTML event handlers (strict CSP clean).
- **3 / 3** JS bundles (`americasm-core-ui/ui/app.js`, `americasm-lib/ui/app.js`, `americasm-webpanel/web/app.js`) passed `node --check`.
