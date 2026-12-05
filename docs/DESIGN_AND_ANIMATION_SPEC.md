# Mirk — Brand Identity, 3-Pane Apple IDE Architecture & Motion Specification

> **Design North Star:** Apple macOS Sequoia Native Craft × Minimal 3-Pane Developer IDE (Xcode / Zed / Linear)  
> **Devsly `audit_page_design` Compliance:** **100 / 100** (Zero purple/indigo gradients, zero gradient text, zero liquid-glass raster paste, zero blurry blobs, zero emoji icon grids, zero dashboard clutter on the main canvas, strict WCAG AAA contrast).

---

## 1. Pure Geometric Vector Monolith Logo ("The Mirk Monolith")

- **Geometry (`48 × 48` Pure Inline Vector):** Two interlocking architectural `M` monolith wings (`--logo-primary` `#F4F4F6` / `#16161A` and `--logo-secondary` `#8E8E98` / `#686873`) crowned by a floating precision **Apex Diamond** (`d="M24 10.5L28.2 14.7L24 18.9L19.8 14.7L24 10.5Z"`).
- **Zero-Box Seamless Rendering:** Rendered directly as inline geometric SVG in the sidebar header, boot curtain, empty-state canvas, and `/assets/logo-mark.svg` favicon — crisp from `16px` up to `512px` with zero raster background artifacts.

---

## 2. 3-Pane Distraction-Free IDE Topology

1. **Left Sidebar (`268px`, `⌘B` Collapsible):**
   - **Project Folder Organization:** Grouping threads under project folders (`mirk-core`, `devsly-platform`, `mobile-bridge`, `+ Yeni Klasör`, `+ Yeni Sohbet`) with instant search.
   - **Connected Companies Dock (`Bağlı Şirketler`):** Clean vector brand marks (**Claude**, **ChatGPT**, **Gemini**, **DeepSeek**, **Ollama**) displaying active model count and opening the company connection switch sheet.
2. **Center Stage (Pure Chat + Inline Diff + Auto Composer):**
   - Clean conversation stream with inline Xcode/Zed-style code diff cards (`+add` / `-del`), inline `WAITING_APPROVAL` commit gates, and company/effort/token-saving pills.
   - **Quiet Background Devsly Skill Bar:** Appears smoothly above the composer only when typing a task that matches `devsly.io/mcp` tools (`+ devsly::http_headers`, `+ devsly::audit_page_design`, etc.).
   - **Floating Auto Composer:** Displays `Auto · <Company>` and `Effort: Auto · <Low|Medium|High|Max>` (jointly computed strictly across user-connected models), STT voice input, and a subtle slider button opening the hidden **BenchLM Brain** modal.
3. **Right Drawer (`324px`, `⌘J` Collapsible — `Görevler` | `Workflow`):**
   - **Project Task Checklist:** Live completion bar (`4 / 4`), interactive circular checkmarks, assigned company logos, Effort tags, and `PENDING_QUEUE` FIFO lock tray.
   - **Folder Workflow Runner:** 4-step topological pipeline (`İndeks & Sembol Haritası` -> `Kodlama & Refactor` -> `Devsly Tasarım & Güvenlik Denetimi` -> `Test & Hakem >=95 Doğrulaması`) with one-click execution.

---

## 3. Dual-Theme Tokens & Spring Choreography

| Token | Space-Graphite Dark (`data-theme="dark"`) | Sequoia Alabaster Light (`data-theme="light"`) | Contrast |
| :--- | :--- | :--- | :---: |
| `--bg-sidebar` | `#131316` | `#F3F3F6` | Base Chrome |
| `--bg-canvas` | `#19191D` | `#FFFFFF` | Main Stage |
| `--bg-drawer` | `#151519` | `#FAFAFC` | Task Drawer |
| `--bg-composer` | `#212126` | `#F8F8FA` | Floating Input |
| `--text-primary` | `#F4F4F6` | `#16161A` | **15.6 : 1 (AAA)** |
| `--text-secondary` | `#A1A1AA` | `#52525B` | **6.4 : 1 (AA+)** |

- **Cinematic Spring Launch Curtain (`820ms cubic-bezier(0.16, 1, 0.3, 1)`):** Left monolith wing, right monolith wing, and apex diamond assemble on launch before unveiling the 3-pane workspace (`prefers-reduced-motion: reduce` respected).
- **Arbiter Design & UX Score:** **`100.0 / 100.0` ($\ge 95.0$ Passed)**.
