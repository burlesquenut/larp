#!/usr/bin/env python3
"""Linux launcher for bandaid (NVIDIA or other GPUs, Proton via umu-run). Python 3 stdlib only.

Usage: play.sh [--series-s] [--intro] [--no-fg] [--dry-run]

Mirrors scripts/launch.ps1 (read at runtime, never edited) and options.ini at the repo root.
Environment: BANDAID_EXE (the exe to run), BANDAID_PREFIX (Wine prefix), PROTONPATH (Proton).
"""
from __future__ import annotations

import argparse
import os
import re
import shlex
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

LINUX = Path(__file__).resolve().parent
ROOT = LINUX.parent                                     # the bandaid repository
LAUNCH_PS1 = ROOT / 'scripts' / 'launch.ps1'
OPTIONS_INI = ROOT / 'options.ini'
GAME_DIR_FILE = ROOT / 'game-dir.txt'
RELEASE = ROOT / 'target' / 'x86_64-pc-windows-msvc' / 'release'
LOG_DIR = ROOT / 'logs'
EXTRA_ENV_FILE = LINUX / 'extra.env'
HOOKS_DIR = LINUX / 'hooks'
UMU = 'umu-run'
STEAM_PROTON = Path.home() / '.local/share/Steam/steamapps/common/Proton - Experimental'
PRINT_PREFIXES = ('LARP_', 'PROTON', 'DXVK', 'WINE')
PRINT_NAMES = ('GAMEID', 'PROTONPATH', 'STORE')
BASIC_KEYS = {'frame_rate', 'stream_budget', 'warm_up', 'mfg_unlocker', 'resolution', 'display_mode',
              'monitor', 'priority', 'ds_triggers', 'ds_lightbar', 'cache_dir', 'data_dir', 'dlss_dir', 'fsr_dir',
              'shared_gpu_memory'}


class LaunchError(Exception):
    pass


@dataclass
class Extra:
    default: str
    values: list[str]
    sets: dict[str, list[tuple[str, str]]]  # value -> [(VAR, val), ...]


@dataclass
class Settings:
    switches: dict[str, str]              # default LARP_* switches, in file order
    extra: dict[str, Extra]               # the $extra table
    opt_defaults: dict[str, str]          # $opt defaults plus each extra row's default


# ---------------------------------------------------------------- launch.ps1 parsing

def _block(lines: list[str], header: str, name: str) -> list[str]:
    for i, line in enumerate(lines):
        if re.match(header, line):
            for j in range(i + 1, len(lines)):
                if re.match(r'^\s*\}\s*$', lines[j]):
                    return lines[i + 1:j]
            raise LaunchError(f"{LAUNCH_PS1}: the {name} block has no closing brace")
    raise LaunchError(f"{LAUNCH_PS1}: no {name} block (bandaid changed its script?)")


def _parse_switches(lines: list[str]) -> dict[str, str]:
    pair = re.compile(r"(LARP_[A-Z0-9_]+)\s*=\s*'([^']*)'")
    out: dict[str, str] = {}
    for line in lines:
        if not line.strip():
            continue
        for m in pair.finditer(line):
            out[m.group(1)] = m.group(2)
        rest = pair.sub('', line).strip(' ;\t')
        if rest:
            raise LaunchError(f"{LAUNCH_PS1}: cannot parse switches line: {line.strip()}")
    if len(out) < 40:
        raise LaunchError(f"{LAUNCH_PS1}: only {len(out)} default switches found (expected 40+)")
    return out


_EXTRA_ROW = re.compile(
    r"^\s*([a-z_][a-z0-9_]*)\s*=\s*@\{\s*default = '([^']*)'; values = @\(([^)]*)\); sets = @\{(.*)\}\s*\}\s*$")
_SET = re.compile(r"'([^']*)'\s*=\s*@\(([^)]*)\)")  # 'value' = @('VAR', 'val' [, 'VAR2', 'val2'])


def _parse_extra(lines: list[str]) -> dict[str, Extra]:
    rows: dict[str, Extra] = {}
    for line in lines:
        if not line.strip():
            continue
        m = _EXTRA_ROW.match(line)
        if not m:
            raise LaunchError(f"{LAUNCH_PS1}: cannot parse extra row: {line.strip()}")
        name, default, values_s, sets_s = m.groups()
        sets: dict[str, list[tuple[str, str]]] = {}
        for sm in _SET.finditer(sets_s):
            pairs = re.findall(r"'([^']*)'", sm.group(2))
            if not pairs or len(pairs) % 2:
                raise LaunchError(f"{LAUNCH_PS1}: sets of {name} need VAR/value pairs: {sm.group(0)}")
            sets[sm.group(1)] = list(zip(pairs[::2], pairs[1::2]))
        if _SET.sub('', sets_s).strip(' ;\t'):
            raise LaunchError(f"{LAUNCH_PS1}: cannot parse sets of {name}")
        rows[name] = Extra(default, re.findall(r"'([^']*)'", values_s), sets)
    if not rows:
        raise LaunchError(f"{LAUNCH_PS1}: the extra table is empty")
    return rows


def parse_launch_ps1(text: str) -> Settings:
    lines = text.splitlines()
    switches = _parse_switches(_block(lines, r'^\s*\$switches = \[ordered\]@\{\s*$', 'switches'))
    extra = _parse_extra(_block(lines, r'^\s*\$extra = \[ordered\]@\{\s*$', 'extra'))
    opt = dict(re.findall(r"(\w+) = '([^']*)'", "\n".join(_block(lines, r'^\s*\$opt = @\{\s*$', 'opt'))))
    if set(opt) != BASIC_KEYS:
        raise LaunchError(f"{LAUNCH_PS1}: $opt keys changed: {sorted(set(opt) ^ BASIC_KEYS)}")
    for k, ex in extra.items():
        opt[k] = ex.default
    return Settings(switches, extra, opt)


# ---------------------------------------------------------------- options.ini

def _in(value: str, allowed) -> bool:
    return value.lower() in {a.lower() for a in allowed}


def parse_options_ini(text: str, settings: Settings, name: str = 'options.ini') -> dict[str, str]:
    opt = dict(settings.opt_defaults)
    for raw in text.lstrip('﻿').splitlines():
        t = re.sub(r'[;#].*$', '', raw).strip()
        if not t:
            continue
        if '=' not in t:
            raise LaunchError(f"{name}: not an option: {raw.strip()}")
        k, v = (x.strip() for x in t.split('=', 1))
        k = k.lower()
        if k not in opt:
            raise LaunchError(f"{name}: not an option: {raw.strip()}")
        opt[k] = v.strip('"')

    for k, ex in settings.extra.items():
        if not _in(opt[k], ex.values):
            raise LaunchError(f"{name}: {k} is one of {', '.join(ex.values)}, not {opt[k]}")
    if not _in(opt['frame_rate'], ['30', '40', '60']):
        raise LaunchError(f"{name}: frame_rate is 30, 40 or 60, not {opt['frame_rate']}")
    if not re.match(r'^(default|[1-9][0-9]{0,6})$', opt['stream_budget'], re.I):
        raise LaunchError(f"{name}: stream_budget is default or a number of MB (as 2000), not {opt['stream_budget']}")
    if not re.match(r'^(main|[1-9][0-9]?)$', opt['monitor'], re.I):
        raise LaunchError(f"{name}: monitor is main or a display's number (as 2), not {opt['monitor']}")
    if not _in(opt['priority'], ['normal', 'above', 'high']):
        raise LaunchError(f"{name}: priority is normal, above or high, not {opt['priority']}")
    if not _in(opt['ds_triggers'], ['auto', 'on', 'off']):
        raise LaunchError(f"{name}: ds_triggers is auto, on or off, not {opt['ds_triggers']}")
    if not _in(opt['ds_lightbar'], ['default', 'red', 'amber', 'white', 'magenta', 'off']):
        raise LaunchError(f"{name}: ds_lightbar is default, red, amber, white, magenta or off, not {opt['ds_lightbar']}")
    if not _in(opt['display_mode'], ['default', 'window', 'borderless']):
        raise LaunchError(f"{name}: display_mode is default, window or borderless, not {opt['display_mode']}")
    if not _in(opt['mfg_unlocker'], ['off', 'on']):
        raise LaunchError(f"{name}: mfg_unlocker is off or on, not {opt['mfg_unlocker']}")
    if not _in(opt['warm_up'], ['used', 'all']):
        raise LaunchError(f"{name}: warm_up is used or all, not {opt['warm_up']}")
    if not re.match(r'^(default|[1-9][0-9]{2,4}x[1-9][0-9]{2,4})$', opt['resolution'], re.I):
        raise LaunchError(f"{name}: resolution is default or a size (as 1920x1080), not {opt['resolution']}")
    return opt


# ---------------------------------------------------------------- paths and environment

_WIN_ABS = re.compile(r'^[A-Za-z]:[\\/]')


def bandaid_path(p: str, base: Path = ROOT) -> str:
    """A path as bandaid gets it: Windows form. Relative paths are under base (the repo)."""
    if _WIN_ABS.match(p):
        return p.replace('/', '\\')
    if not p.startswith(('/', '\\')):
        p = str(base / p.replace('\\', '/'))
    return 'Z:' + p.replace('/', '\\')


def nvidia_present(driver_root: Path = Path('/proc/driver')) -> bool:
    return (driver_root / 'nvidia' / 'version').is_file()


def build_env(outer: dict[str, str], s: Settings, opt: dict[str, str], *, release: Path = RELEASE,
              base: Path = ROOT, no_fg: bool = False, nvidia: bool = False, have_streamline: bool = False,
              have_dlss: bool = False, extra_env: Path | None = None) -> dict[str, str]:
    env = {k: v for k, v in outer.items() if not k.startswith('LARP_')}
    env.update(s.switches)
    env['LARP_FRAME_RATE'] = opt['frame_rate']
    if opt['warm_up'].lower() == 'all':
        env['LARP_WARM'] = 'all'
    if opt['mfg_unlocker'].lower() == 'on':
        env['LARP_MFG_UNLOCKER'] = '1'
    if opt['display_mode'].lower() == 'borderless':
        env['LARP_DISPLAY_MODE'] = 'borderless'
    if opt['monitor'].lower() != 'main':
        env['LARP_MONITOR'] = opt['monitor']
    if opt['ds_triggers'].lower() == 'on':
        env['LARP_DS_TRIGGERS'] = '1'
    elif opt['ds_triggers'].lower() == 'off':
        env['LARP_DS_TRIGGERS'] = '0'
    if opt['ds_lightbar'].lower() != 'default':
        env['LARP_DS_LIGHTBAR'] = opt['ds_lightbar']
    for k, ex in s.extra.items():
        for val, pairs in ex.sets.items():
            if val.lower() == opt[k].lower():
                for var, setval in pairs:
                    env[var] = setval
    if opt['resolution'].lower() != 'default':
        env['LARP_RESOLUTION'] = opt['resolution']
    for key, var in (('cache_dir', 'LARP_CACHE_DIR'), ('data_dir', 'LARP_DATA_DIR')):
        if opt[key].lower() != 'default':
            env[var] = bandaid_path(opt[key], base)
    # As scripts/launch.ps1: none is off; default is the folder beside bandaid.exe, set only if it is there.
    if opt['dlss_dir'].lower() == 'default':
        if have_dlss:
            env['LARP_DLSS_PATH'] = bandaid_path(str(release / 'dlss'), base)
    elif opt['dlss_dir'].lower() != 'none':
        env['LARP_DLSS_PATH'] = bandaid_path(opt['dlss_dir'], base)
    if opt['fsr_dir'].lower() == 'default':
        if (release / 'fsr').is_dir():
            env['LARP_FSR_PATH'] = bandaid_path(str(release / 'fsr'), base)
    elif opt['fsr_dir'].lower() != 'none':
        env['LARP_FSR_PATH'] = bandaid_path(opt['fsr_dir'], base)

    # Each only if not already set (by options.ini or the shell).
    env.setdefault('LARP_NVPROFILE', '0')
    if nvidia:
        env.setdefault('LARP_RT_WHOLE', '1')
        env.setdefault('PROTON_ENABLE_NVAPI', '1')
        env.setdefault('DXVK_ENABLE_NVAPI', '1')
        if not no_fg and opt['frame_generation'].lower() != 'off' and have_streamline:
            env.setdefault('LARP_FRAME_GENERATION', '2x')
            env.setdefault('LARP_FRAME_GENERATOR', 'dlss')
            env.setdefault('LARP_FG_BACKEND', 'streamline')
            if opt['upscaler'].lower() == 'default':
                env.setdefault('LARP_UPSCALER', 'dlss')
        if have_dlss and opt['dlss_dir'].lower() == 'none':
            env.setdefault('LARP_DLSS_PATH', bandaid_path(str(release / 'dlss'), base))
    env.update(read_extra_env(extra_env, base))
    return env


# Values of these are paths bandaid opens itself, so they get the Windows (Z:) form.
_PATH_VARS = {'LARP_SHADER_REPLACE', 'LARP_SHADER_SAVE', 'LARP_CACHE_DIR', 'LARP_DATA_DIR',
              'LARP_DLSS_PATH', 'LARP_FSR_PATH', 'LARP_CAPTURE', 'LARP_PIPELINE_CACHE_DIR'}


def read_extra_env(path: Path | None, base: Path = ROOT) -> dict[str, str]:
    """Optional KEY=VALUE lines applied last (e.g. LARP_SHADER_REPLACE,
    LARP_SHADER_SAVE, LARP_D3D12_DRED ...). `#` starts a comment. Linux paths in the path
    variables are converted to the Windows form bandaid needs."""
    if path is None or not path.is_file():
        return {}
    out: dict[str, str] = {}
    for n, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.split('#', 1)[0].strip()
        if not line:
            continue
        key, sep, val = line.partition('=')
        key, val = key.strip(), val.strip().strip('"').strip("'")
        if not sep or not re.fullmatch(r'[A-Z_][A-Z0-9_]*', key):
            raise SystemExit(f'{path}:{n}: expected KEY=VALUE, got: {raw}')
        if key in _PATH_VARS and val not in ('', '0'):
            val = bandaid_path(os.path.expanduser(val), base)
        out[key] = val
    return out


def env_diff(outer: dict[str, str], final: dict[str, str]) -> list[str]:
    def wanted(k: str) -> bool:
        return k.startswith(PRINT_PREFIXES) or k in PRINT_NAMES

    lines = []
    for k in sorted(set(outer) | set(final)):
        if not wanted(k):
            continue
        if k not in final:
            lines.append(f"- {k}")
        elif k not in outer:
            lines.append(f"+ {k}={final[k]}")
        elif outer[k] != final[k]:
            lines.append(f"~ {k}={final[k]} (was {outer[k]})")
    return lines


def prefix_dir() -> Path:
    if os.environ.get('BANDAID_PREFIX'):
        return Path(os.path.expanduser(os.environ['BANDAID_PREFIX']))
    base = Path(os.environ.get('XDG_DATA_HOME') or Path.home() / '.local/share')
    return base / 'bandaid' / 'prefix'


def proton_path() -> str | None:
    """PROTONPATH if set, else Steam's Proton - Experimental, else None (umu-run fetches UMU-Proton)."""
    if os.environ.get('PROTONPATH'):
        return os.environ['PROTONPATH']
    return str(STEAM_PROTON) if STEAM_PROTON.is_dir() else None


# ---------------------------------------------------------------- game and command

def read_game_dir(path: Path = GAME_DIR_FILE) -> str:
    if not path.is_file():
        raise LaunchError(f"no {path}: create it with one line, the Linux path to the game's folder or its .exe "
                          f"(e.g. echo '/path/to/Game' > {path})")
    text = path.read_text(encoding='utf-8-sig').splitlines()
    title = text[0].strip() if text else ''
    if not title:
        raise LaunchError(f"{path} is empty: put the Linux path to the game's folder or its .exe on its one line")
    if _WIN_ABS.match(title):
        raise LaunchError(f"{path} holds a Windows path; write the game's Linux path")
    return title


def resolve_game(title: str) -> str:
    p = Path(os.path.expanduser(title))
    if p.is_dir():
        progs = sorted(x for x in p.iterdir() if x.is_file() and x.suffix.lower() == '.exe')
        if len(progs) != 1:
            raise LaunchError(f"not one .exe in {p}: point game-dir.txt at the .exe itself")
        p = progs[0]
    if not p.is_file():
        raise LaunchError(f"no game at {p}: check game-dir.txt")
    return str(p)


def build_argv(game_linux: str, opt: dict[str, str], *, exe: Path = RELEASE / 'bandaid.exe',
               intro: bool = False, series_s: bool = False) -> list[str]:
    argv = [UMU, str(exe), 'run', bandaid_path(game_linux), '--execute']
    if series_s:
        argv += ['--console', 'series-s']
    if opt['stream_budget'].lower() != 'default':
        argv += ['--stream-budget', opt['stream_budget']]
    argv.append('--')
    if not intro:
        argv.append('-skipToIIS')
    return argv


# ---------------------------------------------------------------- hooks

def hook(name: str, hooks_dir: Path = HOOKS_DIR) -> Path | None:
    """linux/hooks/<name> if it exists and is executable, else None."""
    p = hooks_dir / name
    return p if p.is_file() and os.access(p, os.X_OK) else None


def run_hook(path: Path, env: dict[str, str]) -> int:
    return subprocess.run([str(path)], cwd=ROOT, env=env, check=False).returncode


# ---------------------------------------------------------------- main

def load_settings() -> Settings:
    if not LAUNCH_PS1.is_file():
        raise LaunchError(f"no {LAUNCH_PS1}: is this the bandaid repository?")
    return parse_launch_ps1(LAUNCH_PS1.read_text(encoding='utf-8-sig'))


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(prog='play.sh', description='Play bandaid on Linux (Proton via umu-run).')
    ap.add_argument('--series-s', action='store_true', help='the game sees an Xbox Series S')
    ap.add_argument('--intro', action='store_true', help='keep the intro video')
    ap.add_argument('--no-fg', action='store_true', help='no Linux frame generation profile')
    ap.add_argument('--dry-run', action='store_true', help='print the environment and command; start nothing')
    args = ap.parse_args(argv)
    try:
        return run(args)
    except LaunchError as e:
        print(f"error: {e}", file=sys.stderr)
        return 1


def run(args: argparse.Namespace) -> int:
    s = load_settings()
    opt = parse_options_ini(OPTIONS_INI.read_text(encoding='utf-8-sig') if OPTIONS_INI.is_file() else '', s)
    exe = Path(os.path.expanduser(os.environ['BANDAID_EXE'])) if os.environ.get('BANDAID_EXE') else RELEASE / 'bandaid.exe'
    if not exe.is_file():
        raise LaunchError(f"no {exe}: build bandaid first (scripts/linux/build.sh), or set BANDAID_EXE")
    if not shutil.which(UMU):
        raise LaunchError(f"{UMU} is not on PATH: install umu-launcher (it provides {UMU})")
    game = resolve_game(read_game_dir())
    nvidia = nvidia_present()
    rel = exe.parent
    have_sl = (rel / 'streamline' / 'sl.interposer.dll').is_file()
    have_dlss = (rel / 'dlss' / 'nvngx_dlss.dll').is_file()

    env = build_env(dict(os.environ), s, opt, release=rel, base=ROOT, no_fg=args.no_fg, nvidia=nvidia,
                    have_streamline=have_sl, have_dlss=have_dlss, extra_env=EXTRA_ENV_FILE)
    prefix = prefix_dir()
    proton = proton_path()
    env.update(WINEPREFIX=str(prefix), GAMEID='umu-default', STORE='none')
    if proton:
        env['PROTONPATH'] = proton
    else:
        env.pop('PROTONPATH', None)
    argv = build_argv(game, opt, exe=exe, intro=args.intro, series_s=args.series_s)
    cache = env.get('LARP_CACHE_DIR', "larp's own (%LOCALAPPDATA%\\larp\\cache)")
    log = LOG_DIR / 'play.log'

    print(f"game: {game}, as an Xbox Series {'S' if args.series_s else 'X'}")
    print(f"gpu: {'NVIDIA' if nvidia else 'not NVIDIA (no NVIDIA profile)'}")
    print(f"options.ini: {opt['frame_rate']} frames a second, resolution {opt['resolution']}, "
          f"stream budget {opt['stream_budget']}")
    print(f"cache: {cache}")
    print(f"prefix: {prefix}; proton: {proton or 'umu-run default (UMU-Proton)'}")
    if opt['priority'].lower() != 'normal':
        print(f"priority {opt['priority']}: not applied on Linux (ignored)")
    if args.dry_run:
        print('env:')
        for line in env_diff(dict(os.environ), env):
            print(f"  {line}")
        print('argv: ' + shlex.join(argv))
        pre, post = hook('pre-launch'), hook('post-exit')
        print(f"hooks: pre-launch {'yes' if pre else 'no'}, post-exit {'yes' if post else 'no'}")
        print('dry run: nothing started')
        return 0

    LOG_DIR.mkdir(parents=True, exist_ok=True)
    if log.exists():
        os.replace(log, LOG_DIR / 'play.prev.log')
    pre, post = hook('pre-launch'), hook('post-exit')
    hook_env = dict(env, BANDAID_LOG=str(log))
    status = 1
    rc: int | None = None
    try:
        if pre:
            print(f"hook: {pre}")
            hrc = run_hook(pre, hook_env)
            if hrc != 0:
                raise LaunchError(f"{pre} exited {hrc}; not starting the game")
        print(f"log:  {log}")
        with open(log, 'wb') as out:
            p = subprocess.Popen(argv, cwd=ROOT, env=env, stdout=out, stderr=subprocess.STDOUT)
            try:
                rc = p.wait()
            except KeyboardInterrupt:
                try:
                    rc = p.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    p.terminate()
                    rc = p.wait()
        print(f"exit {rc}")
        status = rc if rc >= 0 else 128 - rc
    finally:
        if post:
            code = '' if rc is None else str(rc)
            prc = run_hook(post, dict(hook_env, BANDAID_EXIT_CODE=code))
            if prc != 0:
                print(f"warning: {post} exited {prc}")
    return status


if __name__ == '__main__':
    sys.exit(main())
