# Terminal Support

Run `claudectl doctor` to check your terminal's capabilities along with the rest of the install (PATH, hooks, plugin files, brain endpoint, bus, session discovery). The legacy `claudectl --doctor` flag still works for the terminal-only report.

## Compatibility Matrix

| Terminal | Launch (`--new` / `n`) | Switch | Input | Approve | Notes |
|----------|-------------------------|--------|-------|---------|-------|
| **GNOME Terminal** | Yes | - | - | - | Visible launch via `gnome-terminal --window` on Linux |
| **Ghostty** | - | Yes | Yes | Yes | Native AppleScript API, no Kitty-style remote control setup |
| **Kitty** | Yes | Yes | Yes | Yes | `kitty @` remote control |
| **tmux** | Yes | Yes | Yes | Yes | `tmux` pane/window control |
| **WezTerm** | Yes | Yes | Windows only | Windows only | `wezterm cli` launch, pane activation, and `send-text` on native Windows |
| **Windows Terminal** | Yes | - | - | - | Visible launch via `wt.exe` into a new tab (WSL or native Windows) |
| **Warp** | - | Yes | Yes | Yes | Command Palette + System Events |
| **iTerm2** | - | Yes | Yes | Yes | AppleScript + System Events |
| **Terminal.app** | - | Yes | Yes | Yes | AppleScript + System Events |

## Setup Notes

- **GNOME Terminal**: Launch support is verified on Linux under Docker/X11. Remote switch/input/approve automation is intentionally unsupported.
- **Windows Terminal**: Covers visible launch from WSL and from native Windows. It has no command to select a tab or type into one, so there is no switch, input or approve.
- **WezTerm on native Windows**: Input and approve work because claudectl reads `WEZTERM_PANE` from the session process to find its pane. On macOS and Linux that is not possible, so only launch and switch are supported there.
- **Kitty**: Requires `allow_remote_control yes` in `~/.config/kitty/kitty.conf`.
- **Warp, iTerm2, Terminal.app**: Require macOS Automation/Accessibility permission in System Settings > Privacy & Security.
- **tmux**: Assumes claudectl can reach the same tmux server as the Claude panes.
