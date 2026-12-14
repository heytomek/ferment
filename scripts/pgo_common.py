"""Shared workloads for ferment PGO training and measurement.

Every workload runs `fm` in a scratch prefix. One priming step downloads
Homebrew's signed package index and a few bottles; after it, every workload
works from the download cache and a local fixture tap, without the network.
"""

from __future__ import annotations

import gzip
import os
import platform
import shutil
import statistics
import subprocess
from collections.abc import Iterable
from dataclasses import dataclass
from pathlib import Path

REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
FIXTURES = REPOSITORY_ROOT / 'crates' / 'ferment-rb' / 'tests' / 'fixtures'
SENSITIVE_ENV_MARKERS = ('API_KEY', 'CREDENTIAL', 'PASSWORD', 'SECRET', 'TOKEN')
# Formulae and casks with a license file next to them in the fixtures.
TAP_FORMULAE = ('vault', 'pulumi', 'bun', 'flux', 'enos', 'tf2pulumi', 'kiss')
TAP_CASKS = ('hashicorp-vagrant', 'hashicorp-boundary-desktop')
# Bottles the workloads install. Training and held-out sets do not overlap.
TRAINING_BOTTLES = ('jq',)
HELD_OUT_BOTTLES = ('tree',)


@dataclass(frozen=True, slots=True)
class Workload:
    """One `fm` invocation, the text its output must contain, and the
    `fm` arguments that reset the prefix before each run."""

    name: str
    arguments: tuple[str, ...]
    expected_output: str
    repetitions: int = 1
    reset: tuple[str, ...] | None = None
    environment: tuple[tuple[str, str], ...] = ()


def prepare_fixture(root: Path) -> dict[str, str]:
    """Return an environment that confines `fm` to a scratch prefix under
    `root`, without the caller's credentials or Homebrew settings."""

    home = root / 'home'
    home.mkdir(parents=True, exist_ok=True)
    (root / 'prefix').mkdir(parents=True, exist_ok=True)
    environment = {
        key: value
        for key, value in os.environ.items()
        if not any(marker in key.upper() for marker in SENSITIVE_ENV_MARKERS)
        and not key.startswith(('HOMEBREW_', 'FERMENT_'))
    }
    environment.update(
        {
            'HOME': str(home),
            'XDG_CONFIG_HOME': str(home / '.config'),
            'FERMENT_PREFIX': str(root / 'prefix'),
            'HOMEBREW_CACHE': str(root / 'cache'),
            'HOMEBREW_USER_CONFIG_HOME': str(home / '.homebrew'),
            'HOMEBREW_NO_ANALYTICS': '1',
            'HOMEBREW_NO_ENV_HINTS': '1',
            'HOMEBREW_NO_REQUIRE_TAP_TRUST': '1',
            'FERMENT_NO_SELF_UPDATE': '1',
            'NO_COLOR': '1',
        }
    )
    return environment


def install_fixture_tap(binary: Path, environment: dict[str, str]) -> None:
    """Copy the licensed fixture formulae and casks into the tap `pgo/fixtures`."""

    repository = subprocess.run(
        [str(binary), '--repository'],
        env=environment,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    tap = Path(repository) / 'Library' / 'Taps' / 'pgo' / 'homebrew-fixtures'
    for kind, folder, names in (
        ('formula', 'Formula', TAP_FORMULAE),
        ('cask', 'Casks', TAP_CASKS),
    ):
        (tap / folder).mkdir(parents=True, exist_ok=True)
        for name in names:
            shutil.copyfile(FIXTURES / kind / f'{name}.rb', tap / folder / f'{name}.rb')


def prime(binary: Path, environment: dict[str, str], attempts: int = 3) -> None:
    """Download the package index and the workload bottles once, then
    leave the prefix empty. Network errors are retried."""

    bottles = (*TRAINING_BOTTLES, *HELD_OUT_BOTTLES)
    steps = (('update',), ('fetch', '--deps', *bottles))
    for step in steps:
        for attempt in range(1, attempts + 1):
            completed = subprocess.run(
                [str(binary), *step],
                env=environment,
                capture_output=True,
                text=True,
                check=False,
                timeout=600,
            )
            if completed.returncode == 0:
                break
            if attempt == attempts:
                raise RuntimeError(
                    f'`fm {" ".join(step)}` failed {attempts} times; check the network: '
                    f'{(completed.stdout + completed.stderr).strip()}'
                )
    install_fixture_tap(binary, environment)
    environment['HOMEBREW_NO_AUTO_UPDATE'] = '1'


def _install_cycle(name: str, bottle: str, store: str, repetitions: int) -> Workload:
    return Workload(
        name,
        ('install', bottle),
        bottle,
        repetitions=repetitions,
        reset=('uninstall', '--force', '--ignore-dependencies', '--formula', bottle),
        environment=(('FERMENT_KEG_STORE', store),),
    )


def training_workloads() -> tuple[Workload, ...]:
    bottle = TRAINING_BOTTLES[0]
    return (
        Workload('version', ('--version',), 'ferment', repetitions=4),
        Workload('help', ('help',), 'Example usage', repetitions=2),
        Workload('config', ('config',), 'HOMEBREW_VERSION', repetitions=2),
        Workload('info', ('info', 'wget'), 'wget', repetitions=3),
        Workload('info_json', ('info', '--json=v2', 'git'), '"git"', repetitions=3),
        Workload('deps_tree', ('deps', '--tree', 'ffmpeg'), 'ffmpeg', repetitions=3),
        Workload('uses', ('uses', '--eval-all', 'oniguruma'), 'jq', repetitions=2),
        Workload('search', ('search', '/^rip/'), 'ripgrep', repetitions=2),
        Workload('cask_info', ('info', '--cask', '--json=v2', 'firefox'), 'firefox', repetitions=2),
        *(
            Workload(f'tap_{name}', ('info', '--json=v2', f'pgo/fixtures/{name}'), name, repetitions=2)
            for name in TAP_FORMULAE[:-1]
        ),
        Workload(
            'tap_cask',
            ('info', '--cask', '--json=v2', f'pgo/fixtures/{TAP_CASKS[0]}'),
            TAP_CASKS[0],
            repetitions=2,
        ),
        _install_cycle('install_unpack', bottle, '0', 3),
        _install_cycle('install_store', bottle, '1', 3),
        Workload('list', ('list', '--versions'), bottle, repetitions=2),
        Workload('outdated', ('outdated',), '', repetitions=2),
        Workload('leaves', ('leaves',), bottle, repetitions=2),
    )


def held_out_workloads() -> tuple[Workload, ...]:
    bottle = HELD_OUT_BOTTLES[0]
    return (
        Workload('info', ('info', 'python@3.13'), 'python@3.13'),
        Workload('info_json', ('info', '--json=v2', 'curl'), '"curl"'),
        Workload('deps_tree', ('deps', '--tree', 'gdal'), 'gdal'),
        Workload('search', ('search', '/^lib.*ssl/'), 'libressl'),
        Workload('tap_formula', ('info', '--json=v2', f'pgo/fixtures/{TAP_FORMULAE[-1]}'), TAP_FORMULAE[-1]),
        Workload(
            'tap_cask',
            ('info', '--cask', '--json=v2', f'pgo/fixtures/{TAP_CASKS[1]}'),
            TAP_CASKS[1],
        ),
        _install_cycle('install_unpack', bottle, '0', 1),
    )


def reset_prefix(binary: Path, workload: Workload, environment: dict[str, str]) -> None:
    """Run the workload's reset step. It may fail (nothing to uninstall)."""

    if workload.reset is not None:
        subprocess.run(
            [str(binary), *workload.reset],
            env=environment | dict(workload.environment),
            capture_output=True,
            check=False,
            timeout=120,
        )


def run_workload(
    binary: Path,
    workload: Workload,
    *,
    environment: dict[str, str],
    profile_directory: Path | None = None,
    reset: bool = True,
) -> subprocess.CompletedProcess[str]:
    child_environment = environment | dict(workload.environment)
    if reset:
        reset_prefix(binary, workload, environment)
    if profile_directory is not None:
        child_environment['LLVM_PROFILE_FILE'] = str(
            profile_directory / f'ferment-{workload.name}-%m-%p.profraw'
        )
    completed = subprocess.run(
        [str(binary), *workload.arguments],
        env=child_environment,
        text=True,
        capture_output=True,
        check=False,
        timeout=300,
    )
    output = completed.stdout + completed.stderr
    if completed.returncode != 0:
        raise RuntimeError(f'{workload.name} returned {completed.returncode}: {output.strip()}')
    if workload.expected_output not in output:
        raise RuntimeError(
            f'{workload.name} did not contain {workload.expected_output!r}: {output.strip()}'
        )
    return completed


def executable_size(path: Path) -> tuple[int, int]:
    data = path.read_bytes()
    return len(data), len(gzip.compress(data, compresslevel=9, mtime=0))


def host_description() -> str:
    return f'{platform.system()} {platform.machine()}'


def geometric_mean(values: Iterable[float]) -> float:
    values = tuple(values)
    if not values or any(value <= 0 for value in values):
        raise ValueError('geometric mean needs positive values')
    return statistics.geometric_mean(values)
