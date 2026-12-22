# Benchmarks

Скрипты для внешнего сравнения `axion-shm`, `axion-gles`, `foot`, `foot-daemon`, `kitty-default`, `kitty-uncapped`, `ghostty`, `alacritty` (плюс опционального `axion-gles-wallpaper`) и soak-тестирования.

## Зависимости

- Python 3 (только стандартная библиотека).
- Компилятор C (`cc`, `gcc` или `clang`) для сборки `benchmarks/startup_probe.c` (при отсутствии есть fallback на Python-воркер).
- Живая Wayland-сессия (`XDG_RUNTIME_DIR` и `WAYLAND_DISPLAY`). На Hyprland `0.57+` для автоматического перевода окон в `float` и ресайза в `soak.py` используется `hyprctl eval` (Lua API).
- Опциональные пакеты конкурентов (отсутствующие пропускаются с записью в `REPORT.md`):

```sh
sudo pacman -S foot kitty ghostty alacritty ttf-jetbrains-mono
```

## Воспроизведение

```sh
cargo build --manifest-path axion-terminal/Cargo.toml --release

# Проверка без Wayland
python3 benchmarks/run.py --dry-run --quick --out-dir /tmp/axion-bench-dryrun

# Быстрый прогон (~1.5 мин на 8 терминалах)
python3 benchmarks/run.py --quick --out-dir benchmarks/out-quick

# Полная матрица (как в docs/BENCHMARKS.md)
python3 benchmarks/run.py --suite all --rounds 20 --idle-secs 180 --fresh-session-per-round --out-dir benchmarks/out-v0.1.0

# Soak-тесты (цикл 10k строк -> DSR -> RIS -> DSR + ресайз каждые 15 с)
python3 benchmarks/soak.py --backend gles --cycle-mode 10k_ris --duration-secs 300 --sample-secs 5 --resize-secs 15 --out-dir benchmarks/out-soak-gles
python3 benchmarks/soak.py --backend shm  --cycle-mode 10k_ris --duration-secs 120 --sample-secs 5 --resize-secs 15 --out-dir benchmarks/out-soak-shm
```

## Флаги `benchmarks/run.py`

- `--suite all|pty|sync|startup|memory|idle` (по умолчанию `all`)
- `--terminals <name...>` список профилей
- `--rounds <n>` число раундов (по умолчанию `20`)
- `--idle-secs <n>` длительность простоя (по умолчанию `180`)
- `--pty-mib <f>` размер нагрузки на один PTY-поток (по умолчанию `8.0`)
- `--sync-frames <n>` число кадров `?2026` (по умолчанию `120`)
- `--sync-mode paced|lockstep` режим `sync` (по умолчанию `paced`)
- `--sync-hz <f>` частота для `paced` (по умолчанию `60.0`)
- `--fresh-session-per-round` пересоздавать окно на каждом раунде `pty` и `sync`
- `--no-hypr-float` не добавлять временное правило `float` на Hyprland
- `--cols <n>`, `--rows <n>` целевая сетка (по умолчанию `120x36`)
- `--axion-bin <path>` путь к бинарнику `axion-terminal`
- `--wallpaper <path>` файл для профиля `axion-gles-wallpaper`
- `--seed <int>` seed генераторов (по умолчанию `0xa7102026`)
- `--quick` профиль `rounds=2`, `idle=3s`, `pty=1.0 MiB`, `sync=30` кадров
- `--dry-run` проверка конфигов, генераторов и метаданных без запуска Wayland
- `--out-dir <path>` каталог для `raw.json`, `summary.csv`, `REPORT.md`

## Флаги `benchmarks/soak.py`

- `--backend gles|shm` (по умолчанию `gles`)
- `--cycle-mode 10k_ris|mixed` (по умолчанию `10k_ris`)
- `--duration-secs <n>` длительность прогона (по умолчанию `1800`)
- `--sample-secs <n>` интервал замеров (по умолчанию `5`)
- `--resize-secs <f>` интервал ресайза окна (по умолчанию `15.0`)
- `--no-resize` отключить ресайз через `hyprctl`
- `--axion-bin <path>`, `--cols <n>`, `--rows <n>`, `--seed <int>`, `--out-dir <path>`

## Файлы

- `configs/` минимальные конфиги терминалов (`JetBrains Mono 11pt`, `120x36`, `scrollback = 10000`, без мигания курсора и обоев)
- `wayland_proxy.py` Unix-сокет прокси с пересылкой `SCM_RIGHTS` и учётом `wl_surface.commit` после `wl_surface.attach(buffer_id != 0)`
- `startup_probe.c` нативный зонд старта (`CLOCK_MONOTONIC`, `TIOCGWINSZ`, отправка `READY` в Unix-сокет)
- `workloads.py` детерминированные генераторы `ascii`, `utf8`, `truecolor`, `htop`, `codex`, `sync_frames`, `memory_10k`, `soak_frame`
- `metrics.py` чтение `/proc/<pid>/smaps_rollup`, `/proc/<pid>/fdinfo/*` (`drm-resident-*`), `/proc/<pid>/stat`, `/proc/<pid>/status`, `/proc/<pid>/fd`
- `tests/test_benchmarks.py` unit-тесты (запуск: `python3 -m unittest discover -s benchmarks/tests -v`)
