# Product

## Platform

web and in-game overlay

## Users

1. **Players** launching AmericasM into dedicated multiplayer servers: discovering public and whitelisted servers in the Startup Server Browser, connecting through the Custom Loading Screen, building characters in the Character Creator, and playing with live HUD overlays (Cash/Bank, Chat, Scoreboard, 3D Proximity Voice, NUI).
2. **Server Administrators** operating dedicated AmericasM servers via the Admin Control WebPanel (`apps/americasm-webpanel`): toggling modular Lua 5.4 resources and presets, managing live players, whitelists, and bans, tailing console logs, and reviewing audit history.
3. **Directory Operators** running a compatible server directory backend: tracking live verified servers, UDP liveness probes, and moderation rules.

## Product Purpose

AmericasM is a clean-room Rust multiplayer framework and Lua 5.4 scripting engine with encrypted LMP2 ChaCha20-Poly1305 AEAD transport, Ed25519 TOFU server identity pinning, server-authoritative state bags, and 19 modular toggleable Lua resources. Players can discover, join, customize characters, and play smoothly, while server admins manage worlds, permissions, and live operations cleanly.

## Positioning

A clean-room, self-hostable Rust multiplayer runtime and scripting ecosystem combining sub-frame in-game interfaces with zero-dependency static HTML/CSS/JS server administration and NUI overlays.

## Operating Context

- **In-game surfaces (`resources/americasm-core-ui/ui/*`, host overlay integrations):** Rendered over a 1080p full-screen 3D viewport (host overlay + WebView2 NUI), viewed at arm's length on desktop monitors during play sessions.
- **Web surfaces (`apps/americasm-webpanel/web/*`):** Vanilla static HTML/CSS/ES modules served directly by Rust HTTP servers behind strict Content Security Policy (`default-src 'self'`, zero `'unsafe-inline'`, zero external CDN scripts or styles).

## Capabilities and Constraints

- **100% English UI copy** across all web panels, in-game overlays, and documentation.
- **Strict CSP compliance:** All web assets are self-hosted (`default-src 'self'`); no inline `<script>` or `<style>` blocks, no external unpinned CDNs, and zero XSS sinks (`textContent` and safe DOM APIs only).
- **Existing API and DOM contracts preserved:** Keep all HTTP endpoints, auth/CSRF headers, and interactive features working across WebPanel and NUI.
- **Opaque loading backdrop:** Full-screen in-game Startup Server Browser and Custom Loading Screen must be 100% opaque so underlying engine notices never bleed through.
- **Clean-room and singleplayer isolation:** Zero third-party trademark or IP references; zero impact on singleplayer save files or startup flow when multiplayer is disabled.

## Brand Commitments

- Name: **AmericasM**
- Voice: Direct, operational, and grounded, without filler labels or unnecessary jargon.
- **Binding visual rule:** Zero CSS gradients (`linear-gradient`, `radial-gradient`, `conic-gradient`) and zero neon glow or colored blur halos across web panels, NUI, or in-game UI. Every surface, card, banner backdrop, and button uses solid flat fills separated by lightness steps and crisp `1px` borders.

## Product Principles

1. **Clarity under motion:** Every in-game HUD and web control must be readable at a glance during live play or active server administration.
2. **One unified system across game and web:** The in-game browser, loading screen, character creator, HUD, and admin webpanel share one consistent AmericasM visual system.
3. **Zero fake chrome:** Every metric, status indicator, server ping, balance, and resource toggle reflects live runtime state.
4. **Strict security without compromise:** Self-hosted typography, SVG iconography, and flat CSS satisfy strict CSP while staying clean and legible.
