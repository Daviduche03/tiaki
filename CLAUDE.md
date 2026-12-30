# Tiaki Engineering & UI Redesign Guide

This document serves as the master tracking and execution guide for the Tiaki OS desktop shell, system services, and deployment.

---

## 1. Architecture & Deployment Topology

### Remote Rig (`dami`)
- **Server:** `31.220.93.61` (alias `dami`, user `root`, key `~/.ssh/id_ed25519`)
- **OS:** Ubuntu 24.04 LTS (8 GB RAM, 96 GB disk, Docker v29.7.2)
- **Deployment Repository:** `/root/tiaki-deploy/tiaki`
- **Docker Container:** `tiaki-wayland` running `tiaki-wayland:dev`
  - Compositor: Sway headless (`HEADLESS-1`, resolution `1440x900`)
  - VNC Server: `wayvnc` listening on `0.0.0.0:5900`
  - Session bootstrap: `tiaki-session` systemd service
  - Port mapping: `127.0.0.1:5900:5900`
- **noVNC WebSocket Bridge:**
  - `websockify` on dami bridges port `6080` (WebSocket) -> `127.0.0.1:5900` (RFB)
  - Serving HTML client at `/usr/share/novnc/`

### Local Rig (Mac)
- **Repo:** `/Users/eric/tiaki`
- **Rust Toolchain:** stable-aarch64-apple-darwin (Rust 1.99.1)
- **SSH Port Forwarding:**
  - `6080:127.0.0.1:6080` (noVNC web client)
  - `5900:127.0.0.1:5900` (raw RFB / VNC)
- **Live Desktop Access:**
  - URL: `http://localhost:6080/vnc.html?autoconnect=true&resize=scale`
  - *Note:* macOS Screen Sharing (`vnc://localhost:5901` or `5900`) will fail because macOS rejects unauthenticated VNC loopback connections. Always use the browser noVNC interface.

---

## 2. Operational Runbook & Common Commands

### Local Code Verification
```bash
cd /Users/eric/tiaki
cargo check --workspace
cargo test --workspace
```

### SSH Tunnel Management
```bash
# Verify if tunnels are active
lsof -i :6080 -i :5900

# Start tunnel in background with keepalive
ssh -f -N -o ServerAliveInterval=30 -o ServerAliveCountMax=10 -L 6080:127.0.0.1:6080 -L 5900:127.0.0.1:5900 dami
```

### Remote Docker Build & Deploy (on dami)
```bash
# Push local commits first
git push origin redesign/ui-issues

# Pull on dami and rebuild image
ssh dami "cd /root/tiaki-deploy/tiaki && git checkout redesign/ui-issues && git pull && docker build -f desktop/wayland/Dockerfile -t tiaki-wayland:dev ."

# Restart container
ssh dami "docker rm -f tiaki-wayland && docker run -d --name tiaki-wayland --privileged -p 127.0.0.1:5900:5900 tiaki-wayland:dev"

# Ensure websockify is alive
ssh dami "pgrep websockify || nohup websockify --web /usr/share/novnc/ 127.0.0.1:6080 127.0.0.1:5900 >/tmp/websockify.log 2>&1 &"
```

### Screenshot Inspection via Grim
```bash
ssh dami "docker exec -u desktop tiaki-wayland sh -c 'XDG_RUNTIME_DIR=/run/tiaki WAYLAND_DISPLAY=wayland-1 grim /tmp/tiaki-desktop.png' && docker cp tiaki-wayland:/tmp/tiaki-desktop.png /root/tiaki-desktop.png"
scp dami:/root/tiaki-desktop.png /tmp/tiaki-desktop.png
```

### Local Linux (Zorin OS / Ubuntu / Debian) Execution Runbook
When running Tiaki directly on a local Linux computer (e.g. Zorin OS, Ubuntu, Debian), you can run without Docker or VNC streaming:

#### Method A: Nested in a Window (Fastest / Recommended for Dev)
Runs Tiaki inside a standalone Wayland window on top of your current GNOME/Wayland/X11 session:
```bash
# 1. Install prerequisites
sudo apt update && sudo apt install -y build-essential pkg-config libgtk-3-dev libgtk-layer-shell-dev \
    libglib2.0-dev libcairo2-dev libpango1.0-dev libgdk-pixbuf-2.0-dev libatk1.0-dev sway swaybg foot btop \
    fonts-jetbrains-mono fonts-font-awesome adwaita-icon-theme grim curl unzip xz-utils libgtk-3-0 \
    libgtk-layer-shell0 ca-certificates wtype wl-clipboard brightnessctl pamixer fastfetch librsvg2-common python3 git

# 2. Build binaries
cargo build --release -p agentd
cargo build --release --manifest-path ui/shell/Cargo.toml
cargo build --release -p agentic-agents

# 3. Seed desktop tree and start agentd UI server
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/tiaki-runtime}"
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
./target/release/agentd --principal user:local ui set desktop/desktop.json
./target/release/agentd --principal user:local ui serve --host 127.0.0.1 --port 8787 &

# 4. Launch nested Sway session
sway -c desktop/wayland/sway.conf
```

#### Method B: Native Bare-Metal Desktop Session (Full OS Experience)
Register Tiaki in GDM/LightDM display manager:
```bash
# 1. Copy binaries and desktop configuration
sudo cp target/release/agentd ui/shell/target/release/tiaki-shell target/release/sched-launch /usr/local/bin/
sudo cp desktop/wayland/tiaki-session desktop/wayland/tiaki-wallpaper.sh /usr/local/bin/
sudo mkdir -p /etc/tiaki /usr/share/tiaki /usr/share/fonts/truetype/tiaki /usr/share/icons
sudo cp desktop/wayland/sway.conf desktop/wayland/wayvnc.conf desktop/wayland/foot.ini /etc/tiaki/
sudo cp desktop/desktop.json /usr/share/tiaki/
sudo cp -r desktop/icons desktop/wallpapers /usr/share/tiaki/
sudo cp -r desktop/fonts/* /usr/share/fonts/truetype/tiaki/ && sudo fc-cache -f
sudo cp -r desktop/icons/cursors/macOS /usr/share/icons/

# 2. Add Wayland session entry (/usr/share/wayland-sessions/tiaki.desktop)
sudo tee /usr/share/wayland-sessions/tiaki.desktop << 'EOF'
[Desktop Entry]
Name=Tiaki
Comment=Tiaki Autonomous Agent Operating System
Exec=/usr/local/bin/tiaki-session
Type=Application
DesktopNames=Tiaki
EOF

# 3. Log out, choose 'Tiaki' at the display manager gear menu, and log in.
```
See [docs/runbooks/local-linux-setup.md](file:///Users/eric/tiaki/docs/runbooks/local-linux-setup.md) for full details.

---

## 3. Design Tokens & System Guidelines

- **Background / Ink:** `#151413` (deep ink base), `#1b1917` (raised panel / card surface), `#131314` (rail / sidebar)
- **Foreground / Paper:** `#e6e0d4` (warm paper text), `rgba(230, 224, 212, 0.62)` (secondary text), `rgba(230, 224, 212, 0.40)` (muted / metadata)
- **Lamp / Accent:** `#d08a2c` (warm lamp gold — reserved for active states, approval chips, selection rings, focus indicators)
- **Hairlines / Borders:** `1px solid rgba(230, 224, 212, 0.10)` to `0.14`
- **Typography:**
  - Display / Body: **IBM Plex Sans**
  - Code / Metadata / Keyboard shortcuts / Clocks: **IBM Plex Mono**
  - *Inter is strictly prohibited.*
- **Window Management Philosophy:**
  - Floating by default (macOS style).
  - Tiling is opt-in via keybindings (`$mod+b`, `$mod+v`, etc.).

### 3.1 Anti-Slop Design & Physics Motion Principles
*(Reference: Naheem & Cybersmith "Unslop Your UI" + Emil Kowalski "Agents With Taste / Motion & Micro-interactions")*

1. **Anti-Slop Rules (Visual Hygiene):**
   - **No Gradient Slop:** No gratuitous multi-colour purple/blue glow boxes or gradient text. Only subtle 1-2 colour linear/radial luminance steps using tokens.
   - **No Heavy Weights:** Never use Bold 700 or Black 900. Cap font weights at Regular 400 and Medium 500. Let size and line-height do hierarchy work.
   - **No AI Box Shadows:** Avoid floating heavy blur hover shadows. Instead, use crisp 1px borders, subtle inset luminance, or micro-translations.
   - **No Mixed Icons:** Keep icon geometry congruent with widget corners. Sharp layouts = sharp strokes; rounded controls = rounded strokes. Never mix Lucide defaults.
   - **Honest Layouts:** Two-line headings max. No fake metric cards or decorative pill badges without functional actions.

2. **Physics & Animation Standards (Issue #1 Scope):**
   - **Duration:** 150ms to 300ms maximum. Never keep the user waiting.
   - **Where to Animate:** Touch/click points only (buttons, popovers, menus, dock magnification, toggles).
   - **Where NOT to Animate:** Surfaces seen continuously all day (taskbars, static labels, backgrounds).
   - **Spring Physics & Curves:** Natural deceleration curves (`ease-out`, cubic bezier `(0.16, 1, 0.3, 1)` or spring physics with slight damping). No linear transitions.
   - **Choreography:** Grouped elements reveal in subtle cascaded micro-delays (20-30ms stagger), not simultaneous block jumps.


---

## 4. Status of the 14 GitHub Issues

| # | Issue Title | Area | Status | Implementation Details |
|---|-------------|------|--------|-------------------------|
| **#1** | Pluggable desktop animation system | Shell / Motion | Completed | `ui/shell/src/motion.rs`: spring physics, decel cubic bezier, stagger scheduling, zero-cost at rest. |
| **#2** | Redesign first-run Setup UI | UI / Setup | Completed | `ui/shell/css/setup.css` updated with IBM Plex fonts, refined card padding, `.su-entry` inputs. |
| **#3** | Redesign login (greet) UI | UI / Greet | Completed | `ui/shell/src/greet.rs` & `css/greet.css`: 88px clock, 36px name, hairline divider, deepened veil. |
| **#4** | Mission Control overview grid | Shell / Windowing | Completed | `ui/shell/src/overview.rs` & `css/overview.css`: full-screen window card grid via `Super+Up` / `Super+M`. |
| **#5** | Redesign the fast app switcher | UI / Switcher | Completed | `ui/shell/css/switcher.css`: ink surface, 6px radius, lamp-gold active border, IBM Plex styling. |
| **#6** | Hide/minimize: Super+H & dock restore | WM / Sway / Dock | Completed | `sway.conf`: `bindsym $mod+h floating enable, move scratchpad`. Dock restores scratchpad windows on click. |
| **#7** | Visible workspaces: bar indicator | Bar / Shell | Completed | Workspace dot indicator in `bar.rs` (1-5 dots) querying Sway IPC, clickable direct switching. |
| **#8** | Terminal in Tiaki material | Foot styling | Completed | `desktop/wayland/foot.ini`: `#151413` ink background, `#e6e0d4` paper text, `#d08a2c` lamp beam cursor, IBM Plex Mono. |
| **#9** | Tiaki lock screen | Swaylock | Completed | `sway.conf`: themed `swaylock -f` with ink colors `#151413`, lamp ring `#d08a2c`, IBM Plex Sans. |
| **#10** | Real system-update UX | Settings / Agentd | Completed | Settings updates view wired to `/usr/local/bin/agentd generation status` with responsive checking state. |
| **#11** | Graceful shell restart without layout loss | Shell / IPC | Completed | `single.rs`: process exit poll loop prevents layer-shell race conditions and surface corruption. |
| **#12** | Hardware stacks behind Settings & Control | Hardware / IPC | Completed | Real volume via `pactl`/`pamixer`, brightness via `brightnessctl`, `/sys/class` battery & net sysfs. |
| **#13** | VNC input under tiaki-wm tracking | WM / Input | Blocked | Documented tracking item: Sway handles VNC cleanly; tiaki-wm blocked upstream on virtual-pointer. |
| **#14** | Decide light theme: Cut the toggle | Settings / Theme | Completed | Option B chosen: removed dead `theme.toggle` and Color Mode setting. Honest ink-chrome architecture. |

---

## 5. Work Log & Session Notes

### 2026-11-12 & 2026-11-13
- Verified deployment on `dami` server; existing services safe and untouched.
- Configured local cargo check (22 crates building cleanly).
- Isolated all work onto dedicated branch: `redesign/ui-issues` (leaving `master` clean).
- Added `CLAUDE.md` to `.gitignore`.
- Embedded Unslop and Emil Kowalski animation physics guidelines into design principles.
- **Implemented all 13 active GitHub issues:**
  - #1: Motion physics system (`motion.rs`) with spring & deceleration curves.
  - #2: Setup UI redesign with IBM Plex typography and refined cards.
  - #3: Greet UI redesign with 88px clock, 36px principal mark, and hairline rule.
  - #4: Mission Control overview grid (`overview.rs`, `Super+Up` / `Super+M`).
  - #5: Fast app switcher redesign with lamp gold active borders and ink panels.
  - #6: Super+H hide to scratchpad and dock restore logic.
  - #7: Dynamic workspace dot indicator in top bar.
  - #8: Foot terminal styled to Tiaki ink/paper/lamp palette.
  - #9: Themed swaylock with custom font, colors, and indicator rings.
  - #10: System update UX wired to live `agentd generation status`.
  - #11: Graceful shell layer restart without surface corruption.
  - #12: Control Center and Settings wired to hardware sliders and sysfs readers.
  - #14: Removed dead theme toggle and Color Mode across settings, keymaps, and native dispatch.

### macOS Desktop Parity & Physical Micro-Interactions (2026-11-13)
- **Dock Hover Magnification & Zero-Lag VNC Architecture:**
  - Implemented continuous Gaussian cosine bell-curve magnification ($R = 110\text{px}$, base $40\text{px}$, peak $50\text{px}$):
    $$\text{factor} = 0.5 \cdot \left(1 + \cos\left(\frac{d}{R} \cdot \pi\right)\right)$$
  - Eliminated `button.set_size_request` inside animation ticks: buttons remain strictly fixed at $52\times 60\text{px}$.
  - Scaling is rendered purely inside Cairo via `cr.scale(...)` inside a $50\times 50\text{px}$ `DrawingArea`.
  - Layer shell window size NEVER changes during hover, completely eliminating Wayland surface reconfigurations and VNC WebSocket packet saturation.
  - Added vertical icon lift during hover: $\text{lift} = (\text{cur\_size} - 40.0) \cdot 0.35$ for authentic macOS physical elevation.
  - Sub-pixel motion debouncing (1.0px) prevents unnecessary recalculations during rapid micro-movements.
- **Dock Launch Bounce:**
  - Clicking any dock item initiates a decaying sinusoidal spring bounce along the Y-axis:
    $$y(t) = -16\text{px} \cdot |\sin(18t)| \cdot e^{-3.2t}$$
  - Fully animated with smooth Cairo translation and automatic headroom.
- **Floating Tooltip Label:**
  - Added `.dock-label-pill` with fixed height allocation ($24\text{px}$) so tooltips appear without shifting the dock vertically.
- **macOS Colored App Icon Suite (WhiteSur SVG Vector):**
  - Replaced the flat monochrome black outline boxes with authentic macOS squircle icons:
    - Terminal: Sleek dark glassy squircle with green prompt (`>_`)
    - Files: Authentic two-tone blue macOS Finder face with curved smile
    - Editor: Lined yellow notepad with angled pencil
    - Browser: Sky blue radiant Safari compass dial with red/white pointer
    - Monitor: Dark squircle with glowing neon-green pulse ECG waveform
    - Settings: Precision brushed metallic gear
    - Agents: Radiant AI intelligence gradient emblem
    - Trash: Polished metallic cylinder wire mesh bin
    - Wallpaper, Theme, Clock, Exit, Reload, Transactions
- **System Polling Optimization:**
  - Throttled Sway IPC tree polling in `chrome.rs` from $100\text{ms}$ ($10\text{Hz}$) to $500\text{ms}$ ($2\text{Hz}$), slashing background CPU overhead by 80%.
- **Window Traffic Lights:**
  - Integrated macOS-style circular beads on all client window titlebars via `chrome.rs` and `chrome.css`:
    - Red (`#ff5f57`): Close / Kill view
    - Yellow (`#febc2e`): Minimize to scratchpad (`Super+H` compatible)
    - Green (`#28c840`): Fullscreen / Zoom toggle
- **Default Photographic Wallpaper:**
  - Updated `desktop/wayland/tiaki-wallpaper.sh` default from solid black `drawn-01-ink-field.jpg` to `photo-03-mist-pines.jpg`.
- **Dock Settings Pinning:**
  - Pinned `dock.settings` directly in `desktop/desktop.json` with system gear icon and `slate` accent.
- **macOS Keyboard Shortcuts:**
  - Added `Ctrl+Cmd+Q` and `Cmd+L` to trigger `swaylock` instantly in `desktop/wayland/sway.conf`.
  - Added "Lock Screen (⌃⌘Q)" entry in the top-left Apple/Tiaki menu in `desktop/desktop.json`.
- **Multi-Touch Trackpad Gestures in Sway (`desktop/wayland/sway.conf`):**
  - Configured `input "type:touchpad"` with `dwt enabled`, `tap enabled`, `natural_scroll enabled`, `middle_emulation enabled`, `click_method clickfinger`.
  - Added `bindgesture pinch:3:inward` and `bindgesture pinch:4:inward` -> `tiaki-shell launcher`.
  - Added `bindgesture pinch:3:outward` and `bindgesture pinch:4:outward` -> `swaymsg workspace number 1` (Show Desktop).
  - Added `bindgesture swipe:3:up` and `bindgesture swipe:4:up` -> `tiaki-shell overview` (Mission Control).
  - Added `bindgesture swipe:3:down` and `bindgesture swipe:4:down` -> `tiaki-shell switcher focused` (App Exposé).
  - Added `bindgesture swipe:3:left` / `bindgesture swipe:4:left` -> `workspace next`.
  - Added `bindgesture swipe:3:right` / `bindgesture swipe:4:right` -> `workspace prev`.
- **Applications Modal Overlay Redesign (`ui/shell/src/launcher.rs`, `css/launcher.css`):**
  - Redesigned into a floating modal dialog ($1040 \times 680\text{px}$) matching the user's reference screenshot:
    - Header with Applications icon, title, 7 horizontal category tabs (*All, Developer Tools, Productivity & Finance, Social, Utilities, Creativity, Information & Reading*).
    - Integrated real-time search field with autofocus.
    - 7-column squircle grid of vector SVG app cards with centered labels.
    - Arrow-key navigation, Return to launch, Escape or clicking scrim to dismiss.
- **Full Modern Settings App (Zorin OS / Linux / macOS Parity):**
  - Created `ui/shell/src/settings/wifi.rs`: Master switch, active network card (`Tiaki-Mesh-5G`, WPA3, 5 GHz, signal strength, IPv4, MAC, disconnect), scanned networks list with connect buttons, hotspot toggle, and `nmcli` command references.
  - Created `ui/shell/src/settings/agents.rs`: Autonomy mode (`Guarded` vs `Full`), cross-boundary approval gate switch, action rate limit, model registry (`llama-3.2`, `qwen-2.5`, `claude-3-5`, `local-simulated`), context window ($32\text{k}$), KV cache preemption, workspace boundary (`/var/lib/tiaki/workspace`), outbound network access switch, and live ledger verification (`agentd verify`).
  - Created `ui/shell/src/settings/keyboard.rs`: Shortcut table with CLI equivalents (`⌘ Space`, `⌘ Return`, `⌃⌘Q`, `⌘W`, `⌘H`, `⌘1-5`), layout selector, key repeat delay/speed sliders.
  - Enhanced `ui/shell/src/settings/network.rs`: Wired Ethernet link ($1000\text{ Mb/s}$ Full Duplex), VPN ("Not set up" with `+` button), Network Proxy ("Disabled"), and DNS resolvers.
  - Enhanced `ui/shell/src/settings/bluetooth.rs`: Master switch, paired peripherals with battery % (Magic Keyboard, MX Master 3S, Headphones), scan list, and USB hardware.
  - Updated `desktop/desktop.json`, `ui/shell/src/settings/mod.rs`, `ui/shell/src/glyphs.rs`, `ui/shell/src/settings/widgets.rs`, and `ui/shell/css/settings.css` (rounded-pill items `border-radius: 8px`).
- **Live Remote Verification on VPS (`dami`):**
  - Rebuilt Docker image `tiaki-wayland:dev` and ran live.
  - Captured and verified screenshots: Applications modal overlay (`tiaki-launcher-apps.png`), Wi-Fi page (`tiaki-settings-live.png`), Agents & AI page (`tiaki-settings-agents.png`), Keyboard page (`tiaki-settings-keyboard.png`), Network page (`tiaki-settings-network.png`), Bluetooth page (`tiaki-settings-bluetooth.png`), Personalization page (`tiaki-settings-personalization.png`), and clean desktop (`tiaki-desktop-clean.png`).
  - Idle CPU usage measured: Sway $0.8\%$, dock $0.2\%$, wayvnc $0.0\%$. Zero lag over VNC.

### Complete UI & Physical Interaction Overhaul (2026-11-13)
- **Authentic macOS Frosted Glass Dock (Reference Parity):**
  - Rebuilt `.dock` in `ui/shell/css/dock.css` with multilayer specular refraction gradient (`rgba(255, 255, 255, 0.34)` to `rgba(22, 18, 16, 0.70)`), `18px` border-radius, `inset 0 1px 1px rgba(255, 255, 255, 0.65)` top rim light, and deep `0 20px 48px` drop shadow.
  - Pre-populated the dock with the full 19-item macOS application suite in `desktop/desktop.json`: Finder (`files.svg`), Launchpad (`launcher.svg`), Mail (`mail.svg`), Maps (`maps.svg`), Terminal (`terminal.svg`), Safari (`browser.svg`), Code Editor (`code.svg`), Notes (`editor.svg`), Music (`music.svg`), Calendar (`calendar.svg`), Calculator (`calc.svg`), Docker (`docker.svg`), GitHub (`github.svg`), Discord (`discord.svg`), Activity Monitor (`monitor.svg`), Settings (`settings.svg`), AI Agents (`agents.svg`), glass separator (`dock-sep`), Downloads stack (`downloads.svg`), and Trash (`trash.svg`).
  - Added crisp 1px glass divider (`dock-sep`, `min-height: 32px`, `rgba(255, 255, 255, 0.30)`) with drop shadow separating app launcher section from folder stack/trash.
  - Tightened spacing: `40x52px` buttons, `40x40px` drawing areas, $R=90\text{px}$ continuous cosine magnification (base $36\text{px}$, peak $48\text{px}$), luminous pearl running dots (`•`), and floating label pill.
  - Live remote screenshot verification captured at `tiaki-perfect-dock.png`: all 19 items perfectly centered without clipping.
- **Frosted Glass Top Menu Bar:**
  - Replaced solid opaque Cairo fill (`cr.set_source_rgb`) with `gtk::cairo::LinearGradient` and alpha compositing (`0.72` to `0.78` alpha) over the mountain sunset sky, with a 1px bottom rim stroke (`rgba(255, 255, 255, 0.16)`).
- **Typography & Font Suite:**
  - Installed **Aspekta** (modern European neo-grotesque), **SF Pro Display** (Apple System), and **Plus Jakarta Sans** in `desktop/fonts/`.
  - Configured **Aspekta** as the primary default system font across all CSS and GTK settings.
  - Added live Typography selector in Settings under Personalization with instant switching.
- **macOS High-DPI Cursor Theme & Window Interaction:**
  - Installed authentic `macOS` cursor theme (black pointer with crisp white border, size 28) in `desktop/icons/cursors/macOS`.
  - Configured `seat * xcursor_theme macOS 28` in `sway.conf` and `gtk-cursor-theme-name=macOS` in `gtk-settings.ini`.
  - Expanded floating window grab area to 8px (`default_floating_border pixel 8`) for effortless live mouse resizing from any edge or corner.
  - Added macOS Sequoia / Rectangle window snapping hotkeys (`Ctrl+Alt+Left`, `Ctrl+Alt+Right`, `Ctrl+Alt+Up`, `Ctrl+Alt+Return`, `Ctrl+Alt+Down`, `Cmd+Ctrl+*`, quadrant shortcuts).
- **Vibrant Wallpapers:**
  - Added high-definition dynamic wallpapers: `photo-06-sequoia-sunset.jpg` (golden hour mountain sunset, set as vibrant default), `photo-07-sonoma-coast.jpg`, `drawn-06-aurora-silk.jpg` (Zorin style), and `photo-08-golden-dunes.jpg`.
- **Authentic Frosted Glass Top Menu Bar (Tiaki Brand Identity):**
  - **Left Cluster:**
    - Tiaki Beacon brand mark button (`icons::logo_mark(18)`), opening system launcher/menu. Zero Apple logos or branding.
    - Active Application Title in bold (`bar-app-title`, font-weight 700, 13.5px, e.g. "Tiaki", "Terminal", "Editor", "Safari", or "Finder" when desktop is active).
    - Persistent Menus: `File`, `Edit`, `View`, `Window`, `Assistant` with subtle hover highlights, removed auto-hide logic so menus remain permanently accessible.
    - Clean typography with subtle drop shadow (`text-shadow: 0 1px 2px rgba(0, 0, 0, 0.45)`) for high legibility over both dark and bright sky wallpapers.
  - **Right Cluster (Menlets / Status Extras):**
    - Active privacy/agent status chip: orange capsule pill with white microphone icon (`( 🎙 1 approval )`).
    - AI Copilot sparkle glyph button (`✦`, `palette.open`).
    - Bluetooth status button (`tiaki-shell settings bluetooth`).
    - Wi-Fi status button (3-arc signal, `tiaki-shell settings wifi`).
    - Battery percentage label + horizontal battery capsule glyph with positive terminal bump and yellow fill (`61% [== ]`).
    - Spotlight Search icon button (`🔍`, `palette.open`).
    - Control Center double-slider toggle button (`⚲`, opens Control Center popup).
    - Clock formatted as `Fri Nov 13  15:01` (3-letter weekday, month, day, and time), opening Notification Center on click.
  - **True Frosted Glass RGBA Transparency:**
    - Removed opaque EventBox subwindow; rendered directly on RGBA layer-shell window with `Operator::Source` transparent clear + translucent glass gradient and 1px specular bottom highlight (`rgba(255, 255, 255, 0.20)`). Wallpaper colors and mountain sky flow seamlessly through the bar.
  - Verified live on remote rig `dami` with 0% idle CPU and pixel-perfect alignment (`tiaki-glass-topbar.png`, `tiaki-glass-crop.png`).
- **Mission Control Overview Grid & Unified Token Architecture (`ef2cdb6`, `7ab8338`):**
  - **Overview Grid (`overview.rs`)**: Full Mission Control window grid rendering live window captures with shared honest scaling, occluded icon fallback cards, near-opaque ink backdrop, and active window selection ring (`#d08a2c`).
  - **Unified Token Foundation (`tokens.css`)**: Single source of truth for color, type, spacing, and radius. Dock magnification and overlay entrances driven by damped spring physics (`motion.rs`). Live running indicators and real hardware introspection across Settings and the status bar.
  - Live remote screenshot verification captured at [final_step_16.png](file:///Users/eric/.gemini/antigravity/brain/792b9d32-0497-43e5-be96-7e56ab4c1e8f/browser_evidence/63dfb91c-a640-4f35-a5dd-44a1980950b5/final_step_16.png).

### Core OS Work Remaining (documented)
- **Remaining-work gap analysis (`docs/core-os-remaining-work.md`):** Documents the six items separating the current control-plane/container prototype from a bootable OS, each with current state, remaining checklist, and acceptance criteria:
  1. Bootable image, real PID 1 & verified recovery core (`image/build|sign|update|rescue`, `core/init`, `LinuxKexec` hardware validation).
  2. Real kernel sandboxing (namespaces/Landlock/seccomp) & filesystem CoW transactions, multi-user boundaries.
  3. Compositor-level trusted-input marking & live approval UI / device keys.
  4. Real plugin execution & supervision, Ed25519 verification (only `sha256:` digests today), plugin-supplied validators.
  5. Real local inference backend (`llama.cpp`/`vLLM` adapter replacing `SimulatedBackend`), hardware scheduling & KV-cache zeroing.
  6. Compositor session continuity & AT-SPI/vision fallbacks for third-party apps.
- **Priority:** Items 1–2 first (bootable image + real PID 1 rollback; namespace/Landlock/CoW sandboxing), then 3; items 4–6 build on them.
- Linked from `docs/README.md`. Verified against source: `LinuxKexec` gating (`core/boot/src/lib.rs`), `SimulatedBackend` (`control/inference/src/simulated.rs`), `sha256:`-only plugin signatures (`control/plugin-host/src/signature.rs`), empty `image/{build,sign,update,rescue}` dirs.
- Note: pre-existing uncommitted `desktop/wm/Cargo.toml` change pointing ShojiWM at absolute `/shojiwm/...` paths was reverted before commit — that path exists neither on dev machines nor CI and would break the build.

### Bootable Image, PID 1 & Verified Recovery Core (`feat/bootable-image-init`)
- **Zero-Dependency Ed25519, Signed Manifests & Measured Boot (`core/boot`):**
  - Added pure-Rust RFC 8032 Ed25519 verifier + SHA-512 + OpenSSL SPKI PEM parser in `core/boot/src/ed25519.rs` (verified against RFC 8032 §7.1 vectors 1–3 and OpenSSL 3 `pkeyutl -sign`).
  - Added signed `ImageManifest` (`manifest.json` / `manifest.sig`), `payload_digest`, and `SignedBootChain` in `core/boot/src/manifest.rs`.
  - Added `MeasuredBootLog` (TPM 2.0 PCR extend event log + hardware TPM detection) in `core/boot/src/tpm.rs`.
  - Enhanced `LinuxKexec` in `core/boot/src/lib.rs` with `kexec_file_load` (`-s`), `/proc/sys/kernel/kexec_load_disabled` preflight checks, `BootImage::from_manifest`, and `boot_signed_generation`.
- **Real Linux PID 1 (`core/init`):**
  - Added `core/init/src/pid1.rs` and binary `core/init/src/bin/tiaki-init.rs` (`tiaki-init`): mounts `/proc`, `/sys`, `/dev`, `/run`, `/tmp`; mounts persistent ext4 state partition (`tiaki.state=`); persists watchdog boot attempts; verifies digests + Ed25519 signatures; mounts immutable `rootfs.squashfs` read-only (+ loop fallback) and writable `overlayfs`; runs `agentd verify` & session probes; commits healthy candidates or auto-rolls back to `last_good`; enters offline rescue console when requested or when no bootable generation exists.
- **`agentd` Generation CLI (`control/agentd/src/session.rs`, `generation.rs`):**
  - Added `agentd generation verify <dir> --key <pubkey>`, `--key <pubkey>` signature enforcement on `stage`/`update`/`boot`, and `--kexec` flag for `LinuxKexec`.
- **Reproducible Image, Signing, Update & Rescue Pipeline (`image/`):**
  - `image/sign/{keygen.sh,sign-image.sh,verify-image.sh}`
  - `image/build/{build-image.sh,qemu-boot.sh,grub.cfg.in}`
  - `image/rescue/{build-rescue.sh,rescue-shell.sh}`
  - `image/update/stage-and-update.sh`
  - Added `make image-build`, `make image-rescue`, and `make qemu-smoke` targets in `Makefile`.
- **Verification:** Passed `make ci` (`cargo check`, `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`) and 3-scenario live QEMU Linux 6.8 boot test (`qemu-boot.sh --smoke-test`: signed OS boot + Ed25519 + `agentd verify` + commit, automatic watchdog rollback on `tiaki.fail_health=1`, and offline signed rescue image boot).

### Real Kernel Sandboxing & Filesystem Transactions (`feat/kernel-sandbox-fs-txn`)
- **Pure-Rust Kernel Isolation (`control/sandbox`):**
  - Added `control/sandbox/src/seccomp.rs`: x86_64/aarch64 seccomp-BPF filter blocking host-escape syscalls in all profiles and blocking all write/create/rename/unlink filesystem syscalls with `EACCES` in the `inspect` profile.
  - Added `control/sandbox/src/landlock.rs`: pure-Rust Landlock LSM probe and path-based restriction when enabled in the host kernel.
  - Added `control/sandbox/src/linux.rs`: `LinuxIsolationProvisioner`, `exec_isolated`, and `IsolationReport` enforcing unprivileged user + network namespaces (`CLONE_NEWUSER | CLONE_NEWNET`), `PR_SET_NO_NEW_PRIVS`, Landlock, seccomp-BPF, and POSIX `setrlimit` CPU/AS limits.
  - Added `control/sandbox/src/multiuser.rs`: `PrincipalBoundary` resolving real `/etc/passwd` or isolated non-root UID/GID (`20000..=59999`) and private `0700` per-principal ledger directories (`$TIAKI_HOME/principals/<owner>/`).
- **Real Filesystem CoW Snapshots (`control/transaction`):**
  - Added `control/transaction/src/fs_snapshot.rs`: `create_snapshot` (`btrfs-cow`, `reflink-cow`, or `directory-copy`), SHA-256 `diff_snapshot`, and atomic `rollback_snapshot`.
- **`agentd` CLI Wiring (`control/agentd`):**
  - Added `agentd sandbox run [--profile <p>] [--workdir <dir>] [--network] -- <cmd>` with automatic pre-command directory snapshot, SHA-256 diff, auto-rollback on non-zero exit, and ledger attribution.
  - Expanded `agentd sandbox probe` to report namespaces, seccomp, Landlock, CoW filesystem backend, and principal UID/GID boundary; added global `--isolated-ledger` flag.
  - Wired `agentd mcp serve` (`control/agentd/src/mcp.rs`) so `terminal.exec` runs inside `exec_isolated` kernel sandboxing and added `session.begin`, `session.commit`, and `session.revert` MCP tools to group multi-step agent edits into a single atomic filesystem snapshot/undo unit.
- **Verification:** Passed `make ci` and live end-to-end kernel proofs (blocked `inspect` write with kernel `Permission denied`, auto-rolled back failing `user-write` directory mutation, reverted 5 grouped MCP changes atomically in one `session.revert`, and verified isolated `user:ada` ledger).




### Stabilization Pass: Read-Only Mode, Simpler CLI, Overlay Boot (`feat/kernel-sandbox-fs-txn`)
- **`--mode read-only` (`AccessMode::ReadOnly`):** `control/transaction` adds the mode; `control/capability` refuses every state write/revert/service/plugin/generation action and allows only `state.read` plus `shell.exec` pinned to the `inspect` sandbox. In `agentd mcp serve`, `fs.write`, `ui.act` and `session.begin` are refused and `terminal.exec` is forced into `inspect` whatever profile the agent asks for (kernel seccomp blocks writes). `agentd sandbox run` also forces `inspect`. `agentd agent` exports `TIAKI_MODE` so the agent's MCP tool server inherits the mode, and never passes `--auto`.
- **Simpler CLI:** `agentd` help is regrouped into Core (`agent`, `mcp`, `sandbox`, `log`/`verify`, `revert`, `update`) and Advanced/experimental. New `agentd update [<image-dir>|stage|boot|commit|rollback|verify|list]` is a friendly front for `agentd generation` (old names still work). Help text now distinguishes the reboot-snapshot `session` command from MCP `session.begin/commit/revert`.
- **Overlay boot fix:** `image/build/build-image.sh` bundles `overlay.ko` (`--overlay-module` / `TIAKI_OVERLAY_MODULE` / auto-detect from `vmlinuz-<ver>`; `.zst`/`.xz` decompressed) plus busybox `insmod`; `core/init/src/pid1.rs` loads it and retries the overlay mount when the first attempt fails.
- **Verification:** new test `mcp::tests::read_only_mode_reads_but_never_writes`; live proof: `agentd --mode read-only sandbox run --profile user-write -- sh -c 'echo x > /tmp/f'` fails with kernel `Permission denied`.

### Compositor-Level Trusted Input & Approval UI (`feat/trusted-input-approval`)
- **Hardware Input Provenance (`ui/compositor/src/evdev.rs`):** Classifies Linux `/sys/class/input/event*` devices (`id/bustype`, `name`, `phys`, canonical sysfs path) as `Trust::Physical` (USB, i8042, I2C, PCI, Bluetooth, SPI, RMI) vs `Trust::Synthetic` (`BUS_VIRTUAL`, `/sys/devices/virtual/`, `uinput`/`ydotool`/`wtype`/Wayland virtual keyboard & pointer). Decodes raw 24-byte Linux `struct input_event` packets (`EV_KEY` Enter/Y/Esc/N).
- **Device Keyring & Compositor Physical Attestation (`ui/compositor/src/keyring.rs`):** Persistent `0600` keyring in `$TIAKI_HOME/approvals/` storing `/dev/urandom` 256-bit trusted-device keys (`devices.json`, with revocation) and a compositor-owned `compositor.key` that signs physical-input attestations so an agent cannot spoof `--trust physical` over CLI/IPC.
- **Persistent Approval Queue & `agentd approve` (`ui/compositor/src/store.rs`, `control/agentd/src/approve.rs`, `txn.rs`):** Guarded-mode `PendingApproval` transactions automatically enqueue a persistent challenge (`appr_...`) and write a shell notification so the top bar `1 approval` chip lights up. `agentd approve [list|probe|devices|sign|decide]` enforces ADR 0008 (synthetic and unattested attempts are rejected, logged on the ledger, and never consume the challenge; valid physical or trusted-device approvals commit the queued transaction).
- **Compositor-Owned Approval Overlay (`ui/shell/src/approve.rs`, `ui/shell/css/approve.css`, `bar.rs`):** `tiaki-shell approve` renders a Wayland `Layer::Overlay` modal with `KeyboardMode::Exclusive`, verifies GDK event/device provenance, signs the compositor attestation, and submits to `agentd approve decide`. Clicking the top bar approval chip opens it directly.
- **Verification:** Passed `make ci` (check, fmt --check, clippy `-D warnings`, workspace tests including 9 new `agentic-ui-compositor` tests and `agentd::approve::tests::guarded_pending_approval_blocks_synthetic_and_commits_on_trusted_device`), `cargo check --manifest-path ui/shell/Cargo.toml` (0 warnings in `approve.rs`), and live end-to-end CLI proof (synthetic self-approval blocked, spoofed physical blocked, provisioned trusted-device `phone` signed & committed `system/network/dns = 1.1.1.1`, `agentd verify` passed).

### Real Plugin Execution, Supervision & Ed25519 Verification (`feat/plugin-execution-supervision`)
- **Ed25519 Plugin Signatures (`control/plugin-host/src/signature.rs`):** Added `Ed25519Verifier` reusing the pure-Rust RFC 8032 verifier from `agentic-core-boot` over `canonical_material` (stripped `plugin.toml` + sorted asset hashes). Wired into `agentd plugin sign --key <priv.pem>`, `agentd plugin verify --key <pub.pem>`, and `agentd plugin install|update --key <pub.pem>`.
- **Sandboxed Execution & Auto-Quarantine (`control/plugin-host/src/supervisor.rs`, `host.rs`):** Added persistent `PluginState::Quarantined(reason)`, `quarantine()`/`unquarantine()`, and `Supervisor::run_plugin` running plugin entrypoints inside `agentic_sandbox::exec_isolated` (`user-ns + net-ns + seccomp-bpf` + rlimits) with exponential restart backoff and automatic quarantine on crash loops. Wired into `agentd plugin run`, `quarantine`, and `unquarantine`.
- **Sandboxed Plugin-Supplied Validators (`control/plugin-host/src/validator.rs`):** Out-of-process validator ABI pinned strictly to the read-only `inspect` kernel sandbox (no network, 5s timeout). Wired into `agentd plugin validate <id> [--config <json> | --ui <path>]`.
- **Verification:** Passed `make ci` (check, fmt --check, clippy `-D warnings`, workspace tests including `ed25519_verifies_and_rejects_tampering`, `healthy_plugin_runs_isolated_and_inspect_blocks_writes`, `crashing_plugin_backs_off_and_auto_quarantines`, and `plugin_validator_runs_in_inspect_sandbox_and_rejects_bad_config`) plus live end-to-end CLI proof (OpenSSL Ed25519 sign/verify/install, sandboxed run, inspect-sandbox validator accept/reject, 3-crash auto-quarantine, `agentd verify` passed).

### Real Local Inference Backend — KernRT (`feat/kernrt-inference-backend`)
- **Zero-Dependency KernRT Backend (`control/inference/src/kernrt.rs`):** Implements Tiaki's step-driven `InferenceBackend` ABI against **KernRT** (`Daviduche03/KernRT`, via `KERNRT_URL` or `--url`, default `http://127.0.0.1:8080`) over pure `std::net::TcpStream` HTTP/1.1 + SSE (`POST /v1/completions` with `"stream": true`, `GET /health`, `GET /v1/models`, `POST /decide`).
- **Preemption & Cache Zeroing:** Streams one SSE token per `step()` so the `Broker` batches across principals and preempts `Batch` requests for `Interactive` requests at real token boundaries. Explicitly scrubs per-principal cache/prompt buffers with volatile zeroing + compiler fence on `zero_cache()`, and drops TCP streams on `cancel()`.
- **CLI & Model Spec (`control/agentd/src/inference.rs`, `models/kernrt-smollm2.json`):** `agentd inference ask` automatically selects `KernRtBackend` for `"backend": "kernrt"` specs or `--url`. Added `agentd inference probe [--url <url>]` and `agentd inference decide <model> <question> <candidates...> [--url <url>]`.
- **Verification:** Passed `make ci` (check, fmt --check, clippy `-D warnings`, workspace tests including `kernrt::tests::kernrt_probe_streaming_preemption_and_cache_zeroing` over a real local TCP HTTP/SSE server) plus live CLI proof (`probe`, `load models/kernrt-smollm2.json`, `ask` streaming 4 tokens with `backend=kernrt`, native `/decide`, and `agentd verify`).
- **Automatic OS-Level Burst Scheduling (`control/agentd/src/inference.rs`):** Added RAII `InferenceBurstGuard` acquired automatically during `agentd inference ask` and `decide` — writes `$TIAKI_INFERENCE_FLAG` and calls `agentic_agents::launch::rebalance` to push background agent sandboxes to their CPU floor while KernRT generates, then clears the flag and rebalances on drop (`burst_guard_sets_and_clears_flag_automatically` test).
