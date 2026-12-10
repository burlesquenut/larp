# bandaid on Linux

Requirements: `umu-run` (umu-launcher) on PATH. Proton: `PROTONPATH`, else Steam's
"Proton - Experimental" if installed, else umu-run fetches UMU-Proton.

Build first: see `scripts/linux/build.sh` (cross-builds bandaid.exe into
`target/x86_64-pc-windows-msvc/release/`). Or set `BANDAID_EXE` to another build.

Game: put one line in `game-dir.txt` at the repo root: the Linux path to the game folder
(one .exe in it) or to the .exe itself. Not a Windows path.

Usage: `linux/play.sh [--series-s] [--intro] [--no-fg] [--dry-run]`.
Settings: `options.ini` (same keys as `scripts/launch.ps1` reads).

NVIDIA: the GPU profile is on when `/proc/driver/nvidia/version` exists. Frame generation and
DLSS need the Streamline and DLSS DLLs: run `linux/get-nvidia-files.sh` once (needs `gh`).

Hooks: `linux/hooks/pre-launch` runs before the game (a non-zero exit stops the launch).
`linux/hooks/post-exit` runs after it, even on failure, with `BANDAID_EXIT_CODE` (empty if
the game never started) and `BANDAID_LOG`. Both must be executable; `linux/hooks/` is not in git.
`linux/extra.env` holds `KEY=VALUE` lines applied last (`#` comments; path variables take Linux paths).

Log: `logs/play.log` (previous run: `logs/play.prev.log`). Prefix: `BANDAID_PREFIX`, else
`~/.local/share/bandaid/prefix`.

Tests, from the repo root: `python3 -m unittest -v linux/test_launch.py`.
