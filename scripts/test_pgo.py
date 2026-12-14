"""Tests for the ferment PGO build and benchmark programs."""

from __future__ import annotations

import tempfile
import unittest
from argparse import Namespace
from pathlib import Path
from unittest.mock import patch

import benchmark_ferment_pgo
import build_ferment_pgo
from pgo_common import (
    FIXTURES,
    HELD_OUT_BOTTLES,
    TAP_CASKS,
    TAP_FORMULAE,
    TRAINING_BOTTLES,
    geometric_mean,
    held_out_workloads,
    prepare_fixture,
    training_workloads,
)


class BuildPgoTests(unittest.TestCase):
    def test_native_and_linux_musl_targets_can_run(self) -> None:
        self.assertTrue(
            build_ferment_pgo.target_runs_on_host('aarch64-apple-darwin', 'aarch64-apple-darwin')
        )
        self.assertTrue(
            build_ferment_pgo.target_runs_on_host(
                'x86_64-unknown-linux-musl', 'x86_64-unknown-linux-gnu'
            )
        )
        self.assertFalse(
            build_ferment_pgo.target_runs_on_host(
                'aarch64-unknown-linux-gnu', 'x86_64-unknown-linux-gnu'
            )
        )

    def test_hot_count_parser_requires_positive_95th_percentile(self) -> None:
        summary = '123 functions with count >= 41 account for 95% of the total counts.'
        self.assertEqual(build_ferment_pgo.parse_hot_count(summary), 41)
        with self.assertRaises(RuntimeError):
            build_ferment_pgo.parse_hot_count('no detailed summary')
        with self.assertRaises(RuntimeError):
            build_ferment_pgo.parse_hot_count(
                '1 functions with count >= 0 account for 95% of the total counts.'
            )

    def test_optimized_flags_keep_existing_linker_flags(self) -> None:
        profile = Path('profiles') / 'ferment.profdata'
        flags = build_ferment_pgo.optimized_rustflags('-C linker=rust-lld', profile, 27)
        self.assertIn('-C linker=rust-lld', flags)
        self.assertIn(f'-Cprofile-use={profile}', flags)
        self.assertIn('--profile-summary-hot-count=27', flags)

    def test_github_environment_is_appended(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            path = Path(temporary) / 'github-env'
            path.write_text('EXISTING=1\n', encoding='utf-8')
            build_ferment_pgo.write_github_environment(path, '-Cprofile-use=profile')
            self.assertEqual(
                path.read_text(encoding='utf-8'),
                'EXISTING=1\nRUSTFLAGS=-Cprofile-use=profile\n',
            )


class WorkloadTests(unittest.TestCase):
    def test_fixture_confines_fm_and_drops_credentials(self) -> None:
        with (
            tempfile.TemporaryDirectory() as temporary,
            patch.dict(
                'os.environ',
                {
                    'GH_TOKEN': 'private',
                    'HOMEBREW_GITHUB_API_TOKEN': 'private',
                    'HOMEBREW_PREFIX': '/opt/homebrew',
                    'PATH': '/usr/bin',
                },
                clear=True,
            ),
        ):
            environment = prepare_fixture(Path(temporary))
            self.assertTrue(environment['FERMENT_PREFIX'].startswith(temporary))
            self.assertTrue(environment['HOMEBREW_CACHE'].startswith(temporary))
        self.assertNotIn('GH_TOKEN', environment)
        self.assertNotIn('HOMEBREW_GITHUB_API_TOKEN', environment)
        self.assertNotIn('HOMEBREW_PREFIX', environment)
        self.assertEqual(environment['PATH'], '/usr/bin')

    def test_training_and_held_out_sets_do_not_overlap(self) -> None:
        self.assertFalse(set(TRAINING_BOTTLES) & set(HELD_OUT_BOTTLES))
        training = {workload.arguments for workload in training_workloads()}
        held_out = {workload.arguments for workload in held_out_workloads()}
        self.assertFalse(training & held_out)

    def test_fixture_files_exist(self) -> None:
        for name in TAP_FORMULAE:
            self.assertTrue((FIXTURES / 'formula' / f'{name}.rb').is_file(), name)
        for name in TAP_CASKS:
            self.assertTrue((FIXTURES / 'cask' / f'{name}.rb').is_file(), name)


class BenchmarkTests(unittest.TestCase):
    def test_summary_and_change(self) -> None:
        summary = benchmark_ferment_pgo.summarize([1, 2, 3, 4, 5])
        self.assertEqual(summary.median_ns, 3)
        self.assertEqual(summary.p95_ns, 5)
        self.assertAlmostEqual(benchmark_ferment_pgo.percent_change(100, 90), -10.0)

    def test_target_directory_resolves_matched_binaries(self) -> None:
        arguments = Namespace(
            target_dir=Path('target/pgo'),
            target='aarch64-apple-darwin',
            baseline=None,
            pgo=None,
        )
        baseline, pgo = benchmark_ferment_pgo.resolve_binaries(arguments)
        root = arguments.target_dir.resolve()
        self.assertEqual(baseline, root / 'baseline' / 'aarch64-apple-darwin' / 'dist' / 'fm')
        self.assertEqual(pgo, root / 'optimized' / 'aarch64-apple-darwin' / 'dist' / 'fm')

    def test_geometric_mean(self) -> None:
        self.assertAlmostEqual(geometric_mean([1.0, 4.0]), 2.0)
        with self.assertRaises(ValueError):
            geometric_mean([])


if __name__ == '__main__':
    unittest.main()
