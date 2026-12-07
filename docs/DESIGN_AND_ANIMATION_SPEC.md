# Mirk — Brand Identity, 3-Pane Apple IDE Architecture & Motion Specification

> **Design North Star:** Apple macOS Sequoia Native Craft × Minimal 3-Pane Developer IDE (Xcode / Zed / Linear)  
> **Design goals:** no purple/indigo gradients, no gradient text, no raster glass pastes, no blurry blobs, no emoji icon grids, no dashboard clutter on the main canvas, and **WCAG 2.1 AA** contrast for text (AAA only where stated in the table below). A subtle `backdrop-filter: blur(8px)` is used on modal backdrops. The previous "100 / 100" self-score and "strict WCAG AAA" claim were not measured and have been withdrawn.
>
> **Status:** this document describes the UI as built (web UI served by `mirkd`; native window on Windows). Pixel values below were reconciled with `apps/studio/public/styles.css`. Tauri packaging is planned and not built. Labels in the UI are English; Turkish names used in earlier revisions are replaced.

---

## 1. Pure Geometric Vector Monolith Logo ("The Mirk Monolith")

- **Geometry (`48 × 48` Pure Inline Vector):** Two interlocking architectural `M` monolith wings (`--logo-primary` `#F4F4F6` / `#16161A` and `--logo-secondary` `#8E8E98` / `#686873`) crowned by a floating precision **Apex Diamond** (`d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z"`).
- **Zero-Box Seamless Rendering:** Rendered directly as inline geometric SVG in the sidebar header, boot curtain, empty-state canvas, and `/assets/logo-mark.svg` favicon — crisp from `16px` up to `512px` with zero raster background artifacts.

---

## 2. 3-Pane Meta-Orchestrator IDE Topology (`268px <-> 56px Mini-Rail`)

1. **Left Sidebar (`268px`, `⌘B` Collapsible into `56px` Apple Mini-Rail):**
   - **Unified Project & External Agent History:** Automatically organizes native Mirk threads alongside local **Claude Code** (`~/.claude/projects/`), **Antigravity**, **Codex CLI**, and **Cursor** sessions under shared project folders (`mirk-core`, `devsly-platform`, `mobile-bridge`).
   - **`56px` Mini-Rail Mode:** Collapses cleanly into an Apple icon rail keeping the geometric Mirk monolith, quick `+` chat trigger, project folder icons with active indicator bar, live orbital agent pulse ring, and vertical connected-company icons visible at all times.
   - **Connected Companies Dock:** Clean vector brand marks (**Claude**, **ChatGPT**, **Gemini**, **DeepSeek**, **Ollama**). Only providers with a local CLI integration (Claude Code, Codex, Gemini CLI, Ollama) are functional; others are visual placeholders.
2. **Center Stage (Zero-Fatigue Calm Chat + Top-Bar Full-Screen Spatial Stage Toggle):**
   - **Calm Main Workspace:** Zero inline diagrams or banners on the main screen — pure conversation stream, Xcode/Zed-style diff cards, and floating Auto `(Model*, Effort*)` composer.
   - **Full-Screen On-Demand "Live Agent Stage" (`#immersive-stage-btn` / `Esc`):** Clicking the top `Live stage` icon smoothly hides all sidebars and chat panels (`stage-takeover`) to unveil a 60fps Retina `<canvas>` spatial telemetry stage with a 60-tick machined Mirk `StateCapsule` reactor, tapered Bezier signal comets, harmonic verification ripples, and interactive station cards; clicking again restores the exact chat view at 0% idle CPU.
   - **Cross-Agent `StateCapsule` Handoff & Local OS Auto-Discovery:** Automatically scans `~/.claude/projects`, `~/.codex/sessions`, `~/.gemini/tmp`, local Antigravity transcripts, and read-only Cursor `state.vscdb` SQLite databases (plus `.jsonl/.json` file upload), allowing 1-click `StateCapsule` handoff across connected companies.
3. **Right Drawer (`316px`, `Ctrl/⌘+J` Collapsible — `Tasks` | `Workflow`):**
   - **Project Task Checklist:** Live completion bar, interactive circular checkmarks, assigned company logos, Effort tags, and `PENDING_QUEUE` FIFO lock tray.
   - **Folder Workflow Runner:** 4-step topological pipeline with one-click execution.

---

## 3. Dual-Theme Tokens & Spring Choreography

| Token | Space-Graphite Dark (`data-theme="dark"`) | Sequoia Alabaster Light (`data-theme="light"`) | Contrast |
| :--- | :--- | :--- | :---: |
| `--bg-sidebar` | `#131316` | `#F2F2F5` | Base Chrome |
| `--bg-canvas` | `#18181C` | `#FFFFFF` | Main Stage |
| `--bg-drawer` | `#141418` | `#FAFAFC` | Task Drawer |
| `--bg-composer` | `#202025` | `#F8F8FA` | Floating Input |
| `--text-primary` | `#F4F4F6` | `#16161A` | >= 15 : 1 (AAA) |
| `--text-secondary` | `#A1A1AA` | `#52525B` | ~ 6.4-6.9 : 1 (AA) |
| `--text-muted` | `#9A9AA4` | `#5C5C69` | >= 5.1 : 1 (AA), see styles.css |

- **Launch curtain (`cubic-bezier(0.16, 1, 0.3, 1)`, roughly 0.5-0.7 s total):** Left monolith wing, right monolith wing, and apex diamond assemble on launch before unveiling the 3-pane workspace. With `prefers-reduced-motion: reduce` animations and the curtain are disabled.
- **Accessibility status:** a WCAG 2.1 AA pass was applied to contrast, focus visibility, modal focus handling, ARIA roles and live regions, and reduced motion. It has not been verified with an automated audit (axe/Lighthouse) or screen-reader testing; treat conformance as unverified.
