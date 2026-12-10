"""Tests for launch.py. From the repository root: python3 -m unittest -v linux/test_launch.py"""
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))

import launch  # noqa: E402
from launch import LaunchError  # noqa: E402

PS1 = launch.LAUNCH_PS1
BASE = Path('/repo')
REL = BASE / 'target' / 'x86_64-pc-windows-msvc' / 'release'


def _settings():
    return launch.parse_launch_ps1(PS1.read_text(encoding='utf-8-sig'))


class ParseLaunchPs1(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.s = _settings()

    def test_default_switches(self):
        self.assertGreaterEqual(len(self.s.switches), 40)
        self.assertEqual(self.s.switches['LARP_DEFER'], '1')

    def test_extra_upscaler_dlss(self):
        self.assertEqual(self.s.extra['upscaler'].sets['dlss'], [('LARP_UPSCALER', 'dlss')])

    def test_extra_multi_pair_sets(self):
        # pipeline_compile 'sync' sets two switches (as launch.ps1 has it since v1.0.6)
        self.assertEqual(self.s.extra['pipeline_compile'].sets['sync'],
                         [('LARP_COMPILE_ASYNC', 'off'), ('LARP_PIPE_SKIP', 'off')])

    def test_real_options_ini_parses(self):
        opt = launch.parse_options_ini(launch.OPTIONS_INI.read_text(encoding='utf-8-sig'), self.s)
        self.assertEqual(opt['pipeline_compile'], 'async')
        self.assertEqual(opt['display_mode'], 'window')

    def test_extra_vignette_off(self):
        self.assertEqual(self.s.extra['vignette'].sets['off'], [('LARP_NO_VIGNETTE', '1')])
        self.assertEqual(self.s.extra['vignette'].default, 'on')

    def test_opt_defaults(self):
        self.assertEqual(self.s.opt_defaults['frame_rate'], '60')
        self.assertEqual(self.s.opt_defaults['upscaler'], 'default')

    def test_unparseable_block_fails_clearly(self):
        text = PS1.read_text(encoding='utf-8-sig').replace('$switches = [ordered]@{', '$switchez = [ordered]@{', 1)
        with self.assertRaisesRegex(LaunchError, 'no switches block'):
            launch.parse_launch_ps1(text)


class OptionsIni(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.s = _settings()

    def test_comments_and_values(self):
        text = '\ufeff; header\nframe_rate = 30  # comment\n# whole line\n\nupscaler = "dlss"  ; x\n'
        opt = launch.parse_options_ini(text, self.s)
        self.assertEqual(opt['frame_rate'], '30')
        self.assertEqual(opt['upscaler'], 'dlss')

    def test_unknown_key(self):
        with self.assertRaisesRegex(LaunchError, 'not an option: bogus = 1'):
            launch.parse_options_ini('bogus = 1\n', self.s)

    def test_bad_frame_rate(self):
        with self.assertRaisesRegex(LaunchError, 'frame_rate is 30, 40 or 60, not 75'):
            launch.parse_options_ini('frame_rate = 75\n', self.s)

    def test_bad_extra_value(self):
        with self.assertRaisesRegex(LaunchError, 'upscaler is one of'):
            launch.parse_options_ini('upscaler = turbo\n', self.s)

    def test_line_without_equals(self):
        with self.assertRaisesRegex(LaunchError, 'not an option'):
            launch.parse_options_ini('frame_rate\n', self.s)


class Env(unittest.TestCase):
    def setUp(self):
        self.s = _settings()
        self.opt = dict(self.s.opt_defaults)

    def test_outer_larp_removed(self):
        outer = {'LARP_OLD': '1', 'LARP_DEFER': '0', 'HOME': '/home/user'}
        env = launch.build_env(outer, self.s, self.opt, release=REL, base=BASE)
        self.assertNotIn('LARP_OLD', env)
        self.assertEqual(env['LARP_DEFER'], '1')
        self.assertEqual(env['HOME'], '/home/user')

    def test_nvidia_profile(self):
        env = launch.build_env({}, self.s, self.opt, release=REL, base=BASE, nvidia=True)
        self.assertEqual(env['LARP_RT_WHOLE'], '1')
        self.assertEqual(env['PROTON_ENABLE_NVAPI'], '1')
        self.assertEqual(env['DXVK_ENABLE_NVAPI'], '1')
        self.assertEqual(env['LARP_NVPROFILE'], '0')

    def test_other_gpu_gets_only_nvprofile_off(self):
        env = launch.build_env({}, self.s, self.opt, release=REL, base=BASE, nvidia=False,
                               have_streamline=True, have_dlss=True)
        self.assertEqual(env['LARP_NVPROFILE'], '0')
        for var in ('LARP_RT_WHOLE', 'PROTON_ENABLE_NVAPI', 'DXVK_ENABLE_NVAPI', 'LARP_FRAME_GENERATION'):
            self.assertNotIn(var, env)

    def test_frame_generation_only_on_nvidia(self):
        with_fg = launch.build_env({}, self.s, self.opt, release=REL, base=BASE, nvidia=True,
                                   have_streamline=True)
        self.assertEqual(with_fg['LARP_FRAME_GENERATION'], '2x')
        self.assertEqual(with_fg['LARP_FRAME_GENERATOR'], 'dlss')
        self.assertEqual(with_fg['LARP_FG_BACKEND'], 'streamline')
        self.assertEqual(with_fg['LARP_UPSCALER'], 'dlss')
        no_fg = launch.build_env({}, self.s, self.opt, release=REL, base=BASE, nvidia=True,
                                 have_streamline=True, no_fg=True)
        self.assertNotIn('LARP_FRAME_GENERATION', no_fg)

    def test_fg_off_in_options(self):
        opt = dict(self.opt, frame_generation='off')
        env = launch.build_env({}, self.s, opt, release=REL, base=BASE, nvidia=True, have_streamline=True)
        self.assertEqual(env['LARP_FRAME_GENERATION'], 'off')
        self.assertNotIn('LARP_FRAME_GENERATOR', env)
        self.assertNotIn('LARP_UPSCALER', env)

    def test_dlss_path_windows_form(self):
        env = launch.build_env({}, self.s, self.opt, release=REL, base=BASE, nvidia=True, have_dlss=True)
        self.assertEqual(env['LARP_DLSS_PATH'], 'Z:\\repo\\target\\x86_64-pc-windows-msvc\\release\\dlss')

    def test_options_mappings(self):
        opt = dict(self.opt, frame_rate='30', warm_up='all', monitor='2', ds_triggers='off',
                   ds_lightbar='red', resolution='2560x1080', upscaler='dlss-rr', vignette='off',
                   stream_budget='2000', cache_dir='libs/cache')
        env = launch.build_env({}, self.s, opt, release=REL, base=BASE)
        self.assertEqual(env['LARP_FRAME_RATE'], '30')
        self.assertEqual(env['LARP_WARM'], 'all')
        self.assertEqual(env['LARP_MONITOR'], '2')
        self.assertEqual(env['LARP_DS_TRIGGERS'], '0')
        self.assertEqual(env['LARP_DS_LIGHTBAR'], 'red')
        self.assertEqual(env['LARP_RESOLUTION'], '2560x1080')
        self.assertEqual(env['LARP_UPSCALER'], 'dlss-rr')
        self.assertEqual(env['LARP_NO_VIGNETTE'], '1')
        self.assertEqual(env['LARP_CACHE_DIR'], 'Z:\\repo\\libs\\cache')

    def test_extra_env_applied_last(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / 'extra.env'
            f.write_text('LARP_DEFER=0\n')
            env = launch.build_env({}, self.s, self.opt, release=REL, base=BASE, extra_env=f)
            self.assertEqual(env['LARP_DEFER'], '0')

    def test_windows_path_conversion(self):
        self.assertEqual(launch.bandaid_path('/home/user/x/y.exe'), 'Z:\\home\\user\\x\\y.exe')
        self.assertEqual(launch.bandaid_path('libs/cache', Path('/home/user/src')), 'Z:\\home\\user\\src\\libs\\cache')
        self.assertEqual(launch.bandaid_path('D:\\larp\\cache'), 'D:\\larp\\cache')

    def test_diff_lines(self):
        env = launch.build_env({'PROTON_ENABLE_NVAPI': '0', 'HOME': '/x'}, self.s, self.opt, release=REL,
                               base=BASE, nvidia=True)
        diff = launch.env_diff({'PROTON_ENABLE_NVAPI': '0', 'HOME': '/x'}, env)
        self.assertIn('+ LARP_DEFER=1', diff)
        self.assertEqual(env['PROTON_ENABLE_NVAPI'], '0')  # shell value kept, not overridden
        self.assertNotIn('HOME', ' '.join(diff))


class Argv(unittest.TestCase):
    def setUp(self):
        self.s = _settings()
        self.opt = dict(self.s.opt_defaults)
        self.game = '/home/user/x/y.exe'
        self.exe = REL / 'bandaid.exe'

    def test_default_skips_intro(self):
        argv = launch.build_argv(self.game, self.opt, exe=self.exe)
        self.assertEqual(argv[:5], ['umu-run', str(self.exe), 'run', 'Z:\\home\\user\\x\\y.exe', '--execute'])
        self.assertEqual(argv[-2:], ['--', '-skipToIIS'])

    def test_intro_drops_skip(self):
        argv = launch.build_argv(self.game, self.opt, exe=self.exe, intro=True)
        self.assertEqual(argv[-1], '--')

    def test_series_s(self):
        argv = launch.build_argv(self.game, self.opt, exe=self.exe, series_s=True)
        i = argv.index('--console')
        self.assertEqual(argv[i:i + 2], ['--console', 'series-s'])

    def test_stream_budget(self):
        argv = launch.build_argv(self.game, dict(self.opt, stream_budget='2000'), exe=self.exe)
        i = argv.index('--stream-budget')
        self.assertEqual(argv[i + 1], '2000')


class GameDir(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def test_missing_file_message(self):
        with self.assertRaisesRegex(LaunchError, 'create it with one line'):
            launch.read_game_dir(Path(self.tmp) / 'game-dir.txt')

    def test_windows_path_rejected(self):
        p = Path(self.tmp) / 'game-dir.txt'
        p.write_text('D:\\Games\\Bandit\n')
        with self.assertRaisesRegex(LaunchError, 'holds a Windows path'):
            launch.read_game_dir(p)

    def test_linux_path_read(self):
        p = Path(self.tmp) / 'game-dir.txt'
        p.write_text('/games/Bandit\n')
        self.assertEqual(launch.read_game_dir(p), '/games/Bandit')

    def test_folder_with_one_exe(self):
        (Path(self.tmp) / 'fake.exe').write_bytes(b'')
        self.assertEqual(launch.resolve_game(self.tmp), str(Path(self.tmp) / 'fake.exe'))

    def test_folder_with_two_exes(self):
        for n in ('a.exe', 'b.exe'):
            (Path(self.tmp) / n).write_bytes(b'')
        with self.assertRaisesRegex(LaunchError, 'not one .exe'):
            launch.resolve_game(self.tmp)


class Gpu(unittest.TestCase):
    def test_nvidia_detected_from_proc_driver(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertFalse(launch.nvidia_present(Path(root)))
            (Path(root) / 'nvidia').mkdir()
            (Path(root) / 'nvidia' / 'version').write_text('NVRM version: 580\n')
            self.assertTrue(launch.nvidia_present(Path(root)))


class Hooks(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp)

    def _script(self, name, body, mode=0o755):
        p = Path(self.tmp) / name
        p.write_text('#!/bin/sh\n' + body + '\n')
        p.chmod(mode)
        return p

    def test_only_executable_hooks_found(self):
        self._script('pre-launch', 'true', mode=0o644)
        self.assertIsNone(launch.hook('pre-launch', Path(self.tmp)))
        self._script('post-exit', 'true')
        self.assertEqual(launch.hook('post-exit', Path(self.tmp)), Path(self.tmp) / 'post-exit')

    def test_pre_hook_runs_with_log_env(self):
        pre = self._script('pre-launch', 'printf %s "$BANDAID_LOG" > "$(dirname "$0")/ran"')
        rc = launch.run_hook(pre, {'PATH': os.environ['PATH'], 'BANDAID_LOG': '/x/play.log'})
        self.assertEqual(rc, 0)
        self.assertEqual((Path(self.tmp) / 'ran').read_text(), '/x/play.log')

    def test_post_hook_gets_exit_code(self):
        post = self._script('post-exit', 'printf %s "$BANDAID_EXIT_CODE" > "$(dirname "$0")/code"')
        launch.run_hook(post, {'PATH': os.environ['PATH'], 'BANDAID_EXIT_CODE': '7'})
        self.assertEqual((Path(self.tmp) / 'code').read_text(), '7')

    def test_failing_hook_returns_its_code(self):
        bad = self._script('pre-launch', 'exit 3')
        self.assertEqual(launch.run_hook(bad, {'PATH': os.environ['PATH']}), 3)


class Dry(unittest.TestCase):
    def test_missing_game_dir_error(self):
        with tempfile.TemporaryDirectory() as d:
            exe = Path(d) / 'bandaid.exe'
            exe.write_bytes(b'')
            with mock.patch.dict(os.environ, {'BANDAID_EXE': str(exe)}), \
                    mock.patch.object(launch, 'GAME_DIR_FILE', Path('/nonexistent/game-dir.txt')):
                self.assertEqual(launch.main(['--dry-run']), 1)


class ExtraEnv(unittest.TestCase):
    def test_extra_env_paths_converted(self):
        with tempfile.TemporaryDirectory() as d:
            f = Path(d) / 'extra.env'
            f.write_text('# extra settings\nLARP_SHADER_REPLACE=/home/user/fixes/replace\n'
                         'LARP_D3D12_DRED=1\nLARP_SHADER_SAVE=0\n')
            env = launch.read_extra_env(f, BASE)
            self.assertEqual(env['LARP_SHADER_REPLACE'], 'Z:\\home\\user\\fixes\\replace')
            self.assertEqual(env['LARP_D3D12_DRED'], '1')
            self.assertEqual(env['LARP_SHADER_SAVE'], '0')
            f.write_text('not a pair\n')
            with self.assertRaises(SystemExit):
                launch.read_extra_env(f, BASE)

    def test_missing_extra_env_is_empty(self):
        self.assertEqual(launch.read_extra_env(Path('/nonexistent/extra.env')), {})


if __name__ == '__main__':
    unittest.main()
