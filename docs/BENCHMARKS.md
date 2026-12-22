# Benchmarks: Axion Term v0.1.0

Независимый внешний замер нативного `axion-terminal` против `foot`, `foot-daemon`, `kitty-default`, `kitty-uncapped`, `ghostty` и `alacritty`.

## Среда и бинарник

- Git HEAD: `f298180df7e7369b9205d5521191dbca7d82b3e5` (`dirty=True`, незакоммиченные правки P1.2)
- Бинарник: `axion-terminal/target/release/axion-terminal`
- Размер: `3477616` байт
- SHA-256: `8fcf191d9a5dab4f6e6e213f939fe12e6f4c636d28ca2567265c9d1681be2792`
- CPU: `13th Gen Intel(R) Core(TM) i5-13420H` (governor: `performance`)
- GPU: `Intel Corporation Raptor Lake-P [UHD Graphics] [8086:a7a8]` | `NVIDIA GeForce RTX 3050 6GB Laptop GPU [10de:25ac]`
- Ядро / архитектура: `7.3.8-arch1-1` / `x86_64`
- Композитор: `Hyprland 0.57.2` (`1920x1080@144Hz`, `scale = 1`)
- Целевая сетка: `120x36`
- Seed генераторов: `0xa7102026`
- Зонд старта: `native_c` (`benchmarks/startup_probe.c`)
- Управление плавающими окнами: `HyprlandFloatGuard` (`active:lua_eval`)

## Методология

- Все терминалы запускаются через `benchmarks/run.py` с одним и тем же внутренним PTY-воркером и прокси `benchmarks/wayland_proxy.py`.
- Прокси проксирует `SCM_RIGHTS` без потерь и считает только реальные `wl_surface.commit` после `wl_surface.attach` с `buffer_id != 0` (пустые handshake-коммиты `xdg_shell` игнорируются).
- Окончание обработки PTY и `RIS` фиксируется по ответу `DSR` (`\x1b[6n` -> `\x1b[row;colR`).
- Время старта измеряется от `exec` до выполнения обоих условий: строка `READY` от нативного `startup_probe` и первый `wl_surface.attach`+`commit`.
- Память читается из `/proc/<pid>/smaps_rollup` (`RSS`, `PSS`, `USS` = `Private_Clean + Private_Dirty`) и `/proc/<pid>/fdinfo/*` (дедуплицированный по `drm-client-id` `drm-resident-*`). Для `foot-daemon` значения суммируются по `foot --server` и `footclient`.
- Простой измеряется в течение `180 с` после короткого вывода и `DSR`: дельта `CPU ms`, дельта переключений контекста (`vol + invol`) и число `wl_surface.commit`.
- Конфиги выровнены в `benchmarks/configs/`: `JetBrains Mono 11pt`, `scale = 1.0`, `scrollback = 10000`, немигающий курсор, нулевой padding, без обоев. `axion-shm` и `axion-gles` идут отдельными строками.
- Для `alacritty 0.17.0` задано временное Lua-правило `size = { 1080, 720 }`, чтобы окно на Hyprland открывалось в `120x36` вместо стандартных `800x600` (`88x30`).
- Режим полного прогона: `--suite all --rounds 20 --idle-secs 180 --fresh-session-per-round`, длительность `1929.7 s`.

## PTY Ingestion (`8 MiB`, `n = 20`, `120x36`)

Единица измерения: `MiB/s`.

| Терминал | Нагрузка | Медиана | p95 | Статус | Grid | Заметки |
| --- | --- | ---: | ---: | --- | --- | --- |
| `axion-shm` | `ascii` | 331.64 | 374.40 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-shm` | `utf8` | 168.43 | 177.18 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-shm` | `truecolor` | 145.13 | 153.95 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-shm` | `htop` | 435.46 | 452.84 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-shm` | `codex` | 368.62 | 392.35 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-gles` | `ascii` | 355.54 | 401.54 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-gles` | `utf8` | 167.20 | 177.80 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-gles` | `truecolor` | 151.64 | 159.84 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-gles` | `htop` | 440.89 | 462.97 | OK | `120x36` | `n=20 dsr_ok=True` |
| `axion-gles` | `codex` | 375.41 | 392.13 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot` | `ascii` | 177.65 | 221.53 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot` | `utf8` | 83.31 | 89.91 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot` | `truecolor` | 128.49 | 147.84 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot` | `htop` | 254.08 | 265.65 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot` | `codex` | 156.88 | 164.11 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot-daemon` | `ascii` | 200.59 | 227.84 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot-daemon` | `utf8` | 83.77 | 90.60 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot-daemon` | `truecolor` | 139.03 | 150.68 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot-daemon` | `htop` | 255.49 | 262.83 | OK | `120x36` | `n=20 dsr_ok=True` |
| `foot-daemon` | `codex` | 159.46 | 162.76 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-default` | `ascii` | 112.53 | 123.87 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-default` | `utf8` | 78.30 | 80.11 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-default` | `truecolor` | 128.43 | 138.42 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-default` | `htop` | 192.43 | 209.91 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-default` | `codex` | 98.09 | 101.38 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-uncapped` | `ascii` | 124.62 | 133.37 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-uncapped` | `utf8` | 88.75 | 93.26 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-uncapped` | `truecolor` | 155.05 | 161.41 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-uncapped` | `htop` | 268.85 | 302.25 | OK | `120x36` | `n=20 dsr_ok=True` |
| `kitty-uncapped` | `codex` | 115.37 | 119.00 | OK | `120x36` | `n=20 dsr_ok=True` |
| `ghostty` | `ascii` | 443.94 | 519.41 | OK | `120x36` | `n=20 dsr_ok=True` |
| `ghostty` | `utf8` | 93.51 | 99.20 | OK | `120x36` | `n=20 dsr_ok=True` |
| `ghostty` | `truecolor` | 113.81 | 119.19 | OK | `120x36` | `n=20 dsr_ok=True` |
| `ghostty` | `htop` | 384.82 | 487.08 | OK | `120x36` | `n=20 dsr_ok=True` |
| `ghostty` | `codex` | 305.37 | 322.75 | OK | `120x36` | `n=20 dsr_ok=True` |
| `alacritty` | `ascii` | 101.54 | 111.82 | OK | `120x36` | `n=20 dsr_ok=True` |
| `alacritty` | `utf8` | 100.42 | 104.09 | OK | `120x36` | `n=20 dsr_ok=True` |
| `alacritty` | `truecolor` | 123.19 | 128.50 | OK | `120x36` | `n=20 dsr_ok=True` |
| `alacritty` | `htop` | 156.90 | 161.01 | OK | `120x36` | `n=20 dsr_ok=True` |
| `alacritty` | `codex` | 157.74 | 161.89 | OK | `120x36` | `n=20 dsr_ok=True` |

## Synced Render (`120` кадров `?2026`, `paced@60.0Hz`, `n = 20`, `120x36`)

| Терминал | `commit_fps` (медиана) | `p95` | `commits_med` | `ratio` | `in_fps` | Grid |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `axion-shm` | 59.99 | 59.99 | 120 / 120 | 1.00 | 60.0 | `120x36` |
| `axion-gles` | 59.99 | 59.99 | 120 / 120 | 1.00 | 60.0 | `120x36` |
| `foot` | 120.48 | 120.49 | 241 / 120 | 2.01 | 60.0 | `120x36` |
| `foot-daemon` | 120.48 | 120.49 | 241 / 120 | 2.01 | 60.0 | `120x36` |
| `kitty-default` | 119.98 | 119.98 | 240 / 120 | 2.00 | 60.0 | `120x36` |
| `kitty-uncapped` | 59.99 | 59.99 | 120 / 120 | 1.00 | 60.0 | `120x36` |
| `ghostty` | 108.74 | 114.55 | 218 / 120 | 1.81 | 60.0 | `120x36` |
| `alacritty` | 60.49 | 60.49 | 121 / 120 | 1.01 | 60.0 | `120x36` |

## Startup (`startup_probe.c` + первый `wl_surface.attach`+`commit`, `n = 20`)

| Терминал | Медиана (мс) | `p95` (мс) | `probe_ready` (мс) | `first_commit` (мс) | Grid при старте | Статус |
| --- | ---: | ---: | ---: | ---: | --- | --- |
| `axion-shm` | 5.20 | 7.34 | 3.88 | 5.12 | `120x36` | OK |
| `axion-gles` | 42.96 | 46.52 | 3.92 | 42.96 | `120x36` | OK |
| `kitty-uncapped` | 170.97 | 193.18 | 170.97 | 106.25 | `120x36` | OK |
| `kitty-default` | 174.32 | 185.01 | 174.32 | 107.98 | `120x36` | OK |
| `ghostty` | 623.79 | 749.99 | 623.79 | 594.54 | `120x36` | OK |
| `foot-daemon` | 18.15 | 20.56 | 10.00 | 18.15 | `80x24` | `GRID_MISMATCH` |
| `foot` | 29.74 | 38.74 | 18.23 | 29.74 | `80x24` | `GRID_MISMATCH` |
| `alacritty` | 79.84 | 84.58 | 78.73 | 79.84 | `88x30` | `GRID_MISMATCH` |

`GRID_MISMATCH` в `startup` возникает из-за того, что `startup_probe` запрашивает `TIOCGWINSZ` в момент входа, до завершения первого `xdg_toplevel.configure`.

## Memory (`120x36`, единица измерения: KiB)

| Терминал | Состояние | PSS | USS | RSS | GPU `drm-resident` |
| --- | --- | ---: | ---: | ---: | ---: |
| `axion-shm` | `empty` | 8081 | 5436 | 19284 | 0 |
| `axion-shm` | `after_10k` | 19892 | 15148 | 33724 | 0 |
| `axion-shm` | `after_ris` | 19924 | 15180 | 33756 | 0 |
| `axion-gles` | `empty` | 49417 | 26468 | 101876 | 19124 |
| `axion-gles` | `after_10k` | 59955 | 36524 | 113380 | 27648 |
| `axion-gles` | `after_ris` | 59955 | 36524 | 113380 | 27648 |
| `foot` | `empty` | 10244 | 6808 | 23604 | 0 |
| `foot` | `after_10k` | 32211 | 28588 | 45852 | 0 |
| `foot` | `after_ris` | 32223 | 28600 | 45864 | 0 |
| `foot-daemon` | `empty` | 10955 | 7552 | 26088 | 0 |
| `foot-daemon` | `after_10k` | 32476 | 28888 | 47904 | 0 |
| `foot-daemon` | `after_ris` | 32476 | 28888 | 47904 | 0 |
| `kitty-default` | `empty` | 81537 | 54688 | 145696 | 19192 |
| `kitty-default` | `after_10k` | 125793 | 98412 | 191100 | 28008 |
| `kitty-default` | `after_ris` | 88485 | 61104 | 153792 | 28008 |
| `kitty-uncapped` | `empty` | 81552 | 54724 | 145628 | 23288 |
| `kitty-uncapped` | `after_10k` | 126044 | 98660 | 191320 | 32116 |
| `kitty-uncapped` | `after_ris` | 88652 | 61268 | 153928 | 32116 |
| `ghostty` | `empty` | 141319 | 111420 | 217844 | 65940 |
| `ghostty` | `after_10k` | 149565 | 119664 | 226092 | 70048 |
| `ghostty` | `after_ris` | 148921 | 119020 | 225448 | 72100 |
| `alacritty` | `empty` | 62354 | 38832 | 116004 | 29600 |
| `alacritty` | `after_10k` | 97395 | 73668 | 151356 | 31732 |
| `alacritty` | `after_ris` | 97395 | 73668 | 151356 | 31732 |

## Idle (`180 с`, `120x36`)

| Терминал | `CPU ms` | `vol` | `invol` | `wl_surface.commit` |
| --- | ---: | ---: | ---: | ---: |
| `axion-shm` | 10.0 | 122 | 1 | 0 |
| `axion-gles` | 10.0 | 121 | 0 | 0 |
| `foot` | 10.0 | 121 | 0 | 0 |
| `foot-daemon` | 20.0 | 121 | 0 | 0 |
| `kitty-default` | 20.0 | 122 | 0 | 1 |
| `kitty-uncapped` | 10.0 | 121 | 0 | 0 |
| `alacritty` | 30.0 | 185 | 0 | 0 |
| `ghostty` | 430.0 | 1633 | 2 | 300 |

## Soak-тест (`10k строк -> DSR -> RIS -> DSR` + ресайз каждые `15 с`)

Команда ресайза в `benchmarks/soak.py`: `hl.dispatch(hl.dsp.window.resize({ exact = true, x = W, y = H, window = "address:..." }))` с циклом размеров `960x640`, `1440x900`, `1080x720`, `1280x760`. Среда и SHA-256 бинарника совпадают с основной матрицей.

### `axion-gles` (`300 с`, `2831` цикл, `5662` DSR, `0` сбоев, `20` ресайзов)

| Время | PSS (KiB) | USS (KiB) | RSS (KiB) | GPU `drm-resident` (KiB) | FDs |
| --- | ---: | ---: | ---: | ---: | ---: |
| `0.0 с` | 42078 | 26300 | 101968 | 19124 | 13 |
| `60.0 с` | 54943 | 38924 | 116168 | 34168 | 13 |
| `180.0 с` | 55171 | 39152 | 116396 | 36220 | 13 |
| `300.0 с` | 55223 | 39204 | 116448 | 36220 | 13 |

Вторая половина (`150.0 с`): `pss_slope = +25.55 KiB/min`, `gpu_drm_slope = -372.68 KiB/min`, `fd_drift = 0`. Вердикт: `PASS` (пороги: `512 KiB/min`, `fd_delta <= 4`).

### `axion-shm` (`120 с`, `1130` циклов, `2260` DSR, `0` сбоев, `8` ресайзов)

| Время | PSS (KiB) | USS (KiB) | RSS (KiB) | GPU `drm-resident` (KiB) | FDs |
| --- | ---: | ---: | ---: | ---: | ---: |
| `0.0 с` | 7471 | 5284 | 19128 | 0 | 11 |
| `60.0 с` | 21492 | 17632 | 35820 | 0 | 11 |
| `120.0 с` | 21596 | 17736 | 35924 | 0 | 11 |

Вторая половина (`60.0 с`): `pss_slope = +406.68 KiB/min` (прирост с `60` до `120 с`: `104 KiB`), `gpu_drm_slope = 0.0 KiB/min`, `fd_drift = 0`. Вердикт: `PASS`.

Оба бэкенда стабилизируются после прогрева в первую минуту; сохранение объёма после `RIS` в таблице `Memory` объясняется удержанием страниц в пулах аллокатора.
