# Axion Term

Нативный эмулятор терминала для Linux/Wayland на Rust с двумя бэкендами отрисовки: аппаратным GLES 3.1 (SSBO) и программным `wl_shm`. Ядро эмуляции вынесено в отдельный крейт `axion-engine` (ячейка 8 байт, `GpuStyle` 16 байт).

## Текущие возможности

- Рендеринг `gles` (direct-packed SSBO, `EGL_BUFFER_AGE` + `GL_SCISSOR_TEST` по грязным регионам) и `shm` (`wl_shm`). Режим `auto` выбирает GLES и при сбое EGL переключается на SHM.
- Парсер VT/ANSI (CSI, OSC, DCS, APC), alternate screen, `DECSTBM`, synchronized output (`?2026`), reflow при ресайзе, `SGR 38/48/58` (256-color и 24-bit TrueColor, включая форму `58:2::r:g:b`), гиперссылки `OSC 8`.
- Unicode: расчёт ширины через `unicode-width`, комбинирующие символы, ZWJ-эмодзи, вынесение переполняющихся данных (TrueColor + подчёркивание + ссылки + сложные графемы) во внешние таблицы с GC.
- Wayland-протоколы: `xdg_wm_base`, `xdg_decoration_manager_v1`, `wp_fractional_scale_v1`, `wp_viewporter` (с целочисленным fallback через `set_buffer_scale`), `wp_presentation`, `zwp_primary_selection_device_manager_v1`.
- Ввод: XKB с остановкой key-repeat при `wl_keyboard.leave`, fallback на группу 0 (латиница) для `Ctrl`-сочетаний на нелатинской раскладке (`Ctrl+C`, `Ctrl+Shift+C/V`, масштаб).
- Выделение мышью, прокрутка scrollback, SGR-режим мыши, вставка средней кнопкой.
- Чтобы выделить текст за пределами окна, удерживайте левую кнопку мыши и ведите указатель за верхний или нижний край. `Ctrl+Shift+A` выделяет всю доступную историю, `Esc` снимает выделение.
- По умолчанию `Ctrl+C` копирует выделенный текст. Без выделения сочетание передаётся программе. `Ctrl+V` вставляет текст на основном экране. Чтобы отключить эти сочетания и копирование или вставку правой кнопкой мыши, задайте `windows_clipboard = false` в секции `[window]`.
- Локальные сочетания: `Ctrl+Shift+C` (копировать), `Ctrl+Shift+V` (вставить), `Shift+PgUp` / `Shift+PgDn` (прокрутка), `Ctrl++` / `Ctrl+=` / `Ctrl+-` / `Ctrl+0` (масштаб).
- Фоновое изображение (PNG/JPEG/WebP) с асинхронным декодированием и проверкой размеров заголовка до полного чтения.
- В простое event loop не держит активных таймеров (`timeout_ms = -1`, 0 кадров).

### Известные ограничения

- Не реализованы IME (`zwp_text_input_v3`), dead keys / Compose (`xkb::compose`), буфер обмена через `OSC 52` и анимация `SGR 5/6` (`BLINK`).
- Нет встроенных вкладок и сплитов.

## Зависимости и сборка

Системные библиотеки: `wayland-client`, `wayland-egl`, `libxkbcommon`, `freetype`, `harfbuzz`, `fontconfig`, `EGL` (и драйвер GLES для режима `gles`; `shm` работает без EGL).

Сборка из корня репозитория (release-бинарник `axion-terminal/target/release/axion-terminal`, ~3.48 MiB):

```sh
cargo build --manifest-path axion-terminal/Cargo.toml --release
```

Тесты:

```sh
cargo test --manifest-path axion-engine/Cargo.toml --offline --release
cargo test --manifest-path axion-terminal/Cargo.toml --offline
```

Два теста в `axion-terminal` (`auto_recovers_the_failed_frame_and_wallpaper_but_explicit_gles_reports_error`, `gc_pixels_and_wallpaper_lifecycle`) помечены `#[ignore]`, так как требуют живой Wayland/GLES-сессии.

## Запуск и конфигурация

```sh
axion-terminal [OPTIONS]
```

Основные флаги (полный список в `axion-terminal --help`):

- `--config <path>` путь к TOML-конфигу (по умолчанию `$XDG_CONFIG_HOME/axion/axion.toml` или `~/.config/axion/axion.toml`)
- `--renderer auto|gles|shm` выбор графического бэкенда (по умолчанию `auto`)
- `--scheduling adaptive|low-latency|frame-cb` политика отправки кадров
- `--gpu-upload adaptive|partial|full|orphan|ring|persistent` стратегия загрузки SSBO
- `--scissor-dirty` / `--no-scissor-dirty` включение или отключение `GL_SCISSOR_TEST`
- `--cols <n>`, `--rows <n>`, `--scrollback <n>` геометрия сетки и буфер прокрутки (`0..=64000000`)
- `--font-size <pt>` размер шрифта (`6..=48`)
- `--bg <path>`, `--bg-brightness <f>`, `--bg-max-dim <px>`, `--bg-sync` параметры обоев
- `--cmd <command>` (или `-e`) запуск команды через `/bin/sh -c`
- `--exit-on-eof` выход при завершении дочернего процесса
- `--mode interactive|pty|latency-probe|replay|verify|idle|reopen|resize-storm|hybrid-test` режим работы

Пример минимального конфига `~/.config/axion/axion.toml` (показаны значения по умолчанию из `axion-terminal/src/config.rs`):

```toml
[window]
cols = 120
rows = 36
scrollback = 10000
padding_x = 0
padding_y = 0
title = "Axion Term"
app_id = "org.axion.Terminal"
shell = "/usr/bin/fish"

[font]
family = "JetBrains Mono"
size = 12.0
dpi = 96.0
ligatures = false
async_fallbacks = true

[colors]
background = "#1e1e2e"
foreground = "#cdd6f4"
cursor = "#f5e0dc"
selection_bg = "#585b70"

[background]
# path = "/path/to/image.png"
brightness = 0.45
opacity = 1.0
fit = "contain"       # contain | cover
align_x = 1.0
align_y = 0.5
sync_load = false
downscale_max_dim = 4096

[render]
renderer = "auto"     # auto | gles | shm
scheduling = "adaptive"
gpu_upload = "adaptive"
scissor_dirty = true
gpu_timer_queries = false
bsu_timeout_ms = 16
early_pty = true
hybrid_shm_bootstrap = false
```

Кэш сохраняется в `$XDG_CACHE_HOME/axion` (`~/.cache/axion`).

На системах с гибридной графикой (Intel + NVIDIA) для запуска на встроенном GPU используется обёртка со снятием `__NV_PRIME_RENDER_OFFLOAD` и заданием `DRI_PRIME='pci-0000_00_02_0'` и `__EGL_VENDOR_LIBRARY_FILENAMES=/usr/share/glvnd/egl_vendor.d/50_mesa.json`.

## Benchmarks

Сравнение выполнено внешним стендом `benchmarks/run.py` (без опоры на внутреннюю телеметрию терминалов). Условия: `JetBrains Mono 11pt`, `120x36`, `scrollback = 10000`, немигающий курсор, без обоев, `n = 20` раундов в случайном порядке с пересозданием окна на каждый раунд (`--fresh-session-per-round`).

Среда: `i5-13420H` (`performance`), `Intel UHD + RTX 3050`, `Hyprland 0.57.2` (`1920x1080@144Hz`, `scale = 1`), Linux `7.3.8-arch1-1`. Бинарник `axion-terminal`: `3477616` байт, SHA-256 `8fcf191d9a5dab4f6e6e213f939fe12e6f4c636d28ca2567265c9d1681be2792`. Полные данные и методика: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).

### PTY Ingestion (медиана МиБ/с, `8 MiB`, `120x36`, `dsr_ok=True`)

| Терминал | `ascii` | `utf8` | `truecolor` | `htop` | `codex` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `axion-gles` | 355.5 | 167.2 | 151.6 | 440.9 | 375.4 |
| `axion-shm` | 331.6 | 168.4 | 145.1 | 435.5 | 368.6 |
| `ghostty` | 443.9 | 93.5 | 113.8 | 384.8 | 305.4 |
| `foot-daemon` | 200.6 | 83.8 | 139.0 | 255.5 | 159.5 |
| `foot` | 177.7 | 83.3 | 128.5 | 254.1 | 156.9 |
| `kitty-uncapped` | 124.6 | 88.8 | 155.1 | 268.9 | 115.4 |
| `kitty-default` | 112.5 | 78.3 | 128.4 | 192.4 | 98.1 |
| `alacritty` | 101.5 | 100.4 | 123.2 | 156.9 | 157.7 |

### Synced Render (`120` кадров `?2026` при `60 Hz`, `120x36`)

| Терминал | `commit_fps` | `commits / 120` | `ratio` |
| --- | ---: | ---: | ---: |
| `axion-shm` | 59.99 | 120 / 120 | 1.00 |
| `axion-gles` | 59.99 | 120 / 120 | 1.00 |
| `kitty-uncapped` | 59.99 | 120 / 120 | 1.00 |
| `alacritty` | 60.49 | 121 / 120 | 1.01 |
| `kitty-default` | 119.98 | 240 / 120 | 2.00 |
| `foot` / `foot-daemon` | 120.48 | 241 / 120 | 2.01 |
| `ghostty` | 108.74 | 218 / 120 | 1.81 |

### Startup (`startup_probe.c` + первый `wl_surface.attach`+`commit`, `n = 20`)

| Терминал | Медиана (мс) | `p95` (мс) | Grid при старте |
| --- | ---: | ---: | --- |
| `axion-shm` | 5.20 | 7.34 | `120x36` |
| `foot-daemon`* | 18.15 | 20.56 | `80x24` |
| `foot`* | 29.74 | 38.74 | `80x24` |
| `axion-gles` | 42.96 | 46.52 | `120x36` |
| `alacritty`* | 79.84 | 84.58 | `88x30` |
| `kitty-uncapped` | 170.97 | 193.18 | `120x36` |
| `kitty-default` | 174.32 | 185.01 | `120x36` |
| `ghostty` | 623.79 | 749.99 | `120x36` |

### Memory и Idle (`120x36`, простой `180 с`)

| Терминал | `empty` PSS | `after_10k` PSS (GPU) | `after_ris` PSS | Idle CPU (мс) | Idle `commits` |
| --- | ---: | ---: | ---: | ---: | ---: |
| `axion-shm` | 7.9 MiB | 19.4 MiB (0.0) | 19.5 MiB | 10.0 | 0 |
| `foot` | 10.0 MiB | 31.5 MiB (0.0) | 31.5 MiB | 10.0 | 0 |
| `foot-daemon` | 10.7 MiB | 31.7 MiB (0.0) | 31.7 MiB | 20.0 | 0 |
| `axion-gles` | 48.3 MiB | 58.5 MiB (27.0) | 58.5 MiB | 10.0 | 0 |
| `alacritty` | 60.9 MiB | 95.1 MiB (31.0) | 95.1 MiB | 30.0 | 0 |
| `kitty-default` | 79.6 MiB | 122.8 MiB (27.4) | 86.4 MiB | 20.0 | 1 |
| `kitty-uncapped` | 79.6 MiB | 123.1 MiB (31.4) | 86.6 MiB | 10.0 | 0 |
| `ghostty` | 138.0 MiB | 146.1 MiB (68.4) | 145.4 MiB | 430.0 | 300 |

\* В `startup` строки `foot`, `foot-daemon` и `alacritty` помечены как `GRID_MISMATCH`: `startup_probe` читает `TIOCGWINSZ` до прихода первого `xdg_toplevel.configure`. В остальных сьютах все 8 участников работали в `120x36`.

После `RIS` память в `axion`, `foot` и `alacritty` не возвращается в ОС сразу, а удерживается в пулах аллокатора. В soak-тесте (`10k строк -> DSR -> RIS -> DSR` + ресайз каждые 15 с) оба бэкенда вышли на плато с дрейфом FD `0`: `axion-gles` за 5 мин (`2831` цикл, `20` ресайзов) стабилизировался на `PSS 53.9 MiB` / `GPU 35.4 MiB`, `axion-shm` за 2 мин (`1130` циклов, `8` ресайзов) на `PSS 21.1 MiB`.

## Status / License

Версия `v0.1.1` (`axion-engine` `0.1.0`, `axion-terminal` `0.1.1`). [История изменений](docs/CHANGELOG.md).

Лицензия: MIT ([LICENSE](LICENSE)).
