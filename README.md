# Leek Build

**[🌐 leekbuild.site](https://leekbuild.site/)** · **[📦 Releases](https://github.com/Leekk11/LeekBuild/releases)** · **[💬 Telegram @leek_channel](https://t.me/leek_channel)**

**Leek Build** — open-source лаунчер нового дизайна (**Leek Build Studio**) и оптимизированное ядро запуска для Windows x64, сфокусированные на снижении расхода ОЗУ/VRAM (особенно на 16 ГБ ПК и 8–12 ГБ видеокартах), ускорении стриминга текстур и автономных OTA-обновлениях с проверкой SHA-256.

> [!NOTE]
> Репозиторий и релизные архивы **не содержат** оригинальных файлов игры, ассетов, сохранений, кэшей или проприетарных SDK. Используется ваша локальная копия игры.

---

## Скачать

- **Официальный сайт:** [leekbuild.site](https://leekbuild.site/)
- **Установщик Windows (.exe):** `LeekBuild-1.0.6-Setup.exe` — [GitHub Releases](https://github.com/Leekk11/LeekBuild/releases/latest)
- **Portable-архив (.zip):** `leek-build-1.0.6-win64.zip` — [GitHub Releases](https://github.com/Leekk11/LeekBuild/releases/latest)
- **Новости и канал обновлений:** [@leek_channel](https://t.me/leek_channel)

---

## Главные возможности (v1.0.6)

### Лаунчер Leek Build Studio
- **Автоадаптация под железо ПК:** автоматическое определение видеокарты, бюджета VRAM, числа потоков CPU и аппаратной поддержки **DirectX 12 Mesh Shaders** (с предупреждением для старых карт).
- **Живой расчёт VRAM и пресеты:** наглядная шкала расхода памяти и пресеты (`Макс. FPS`, `Производительность`, `Баланс`, `Качество`, `Свой вариант`).
- **5 палитр в 1 клик + Palette Studio:** быстрая смена темы прямо в сайдбаре (`Leek Build`, `Vice`, `Ocean`, `Leonida`, `Obsidian`) и полная настройка токенов.
- **Свои OTA-обновления:** проверка и установка обновлений напрямую с `https://leekbuild.site/updates/latest.json` с проверкой SHA-256 и парного `LEEK-BUILD-ID`, без сторонней телеметрии.
- **Встроенный менеджер сохранений и модов:** авто-бэкап сохранений перед заменой, управление `shader-replace`, `Rain Fix`, `DLSS INT8`, `Ultrawide / No Letterbox`.

### Оптимизации ядра (`leek_build.exe`, x86-64-v3 + Fat LTO)
- **Стриминг текстур и моделей (хотфикс 1.0.6):** исправлено голодание очереди DirectStorage при `frame_rate = 120` (устранены «пластилиновые» NPC/машины и синяя миникарта: `LARP_ADAPTIVE_MIP_LIMITS` переведён в безопасный opt-in `=1` с нижней границей 60 FPS, `MIN_BATCH = 64`). Включены `LARP_STREAM_BURST`, 6 GPU-арен детайла и кэш `DirectStorage` от `4–6 ГиБ` свободного места с 3 основными воркерами на 6-ядерных CPU.
- **Оптимизация под 16 ГБ ОЗУ:** исправлен ложный сброс стриминга мипов и 192-МБ `inflate_cache` при свободном commit ≥ 2 ГиБ; порог `drivercache retrim` снижен до 512 МиБ (убраны подвисания по 600–850 мс во время езды); перенесены патчи экономии ОЗУ и VRAM (`mimalloc`, кучи 16 МиБ, ленивые `depth-UAV`, точный учёт 2-МиБ выравнивания NVIDIA).
- **Стабильность GPU:** исправлена гонка первого бинда сырых PSO (`SetPipelineState` / `0xC0000005` на NVIDIA), кэшированы `BindNeeds` и lock-free `CardBefore`.
- **Совместимость кэша шейдеров:** сохранён `shader-key = 683148c121b73f9a`.

---

## Системные требования

| Компонент | Минимум / Рекомендуемо |
| --- | --- |
| **ОС** | Windows 10 / 11 x64 |
| **Процессор** | x86-64-v3 (AVX2 / FMA / BMI2), от 6 ядер / 12 потоков |
| **ОЗУ** | от 16 ГБ RAM + SSD (файл подкачки по выбору системы) |
| **Видеокарта** | DirectX 12 с Mesh Shaders и Shader Model 6.6: NVIDIA RTX 2000+ / AMD RX 6000+ (от 8 ГБ VRAM) |

> Для видеокарт без аппаратных Mesh Shaders (например, **AMD RX 5700 XT / RDNA 1**) готовится отдельная ветка **Leek Build Legacy** с compute-эмуляцией (`NoMesh`).

---

## Быстрый старт

1. Скачай **`LeekBuild-1.0.6-Setup.exe`** (устанавливает лаунчер в `C:\LeekBuild` и создаёт ярлык на рабочем столе) или распакуй **`leek-build-1.0.6-win64.zip`** в папку на SSD.
2. Запусти `leek_build-launcher.exe`, перейди в **Настройки → Лаунчер → Папки** и укажи путь к папке с игрой (`game_scarlett_master.exe`).
3. В разделе **Настройки → Графика** выбери профиль (для 16 ГБ ОЗУ и RTX 3060 рекомендуется **Series S** + **DLSS Качество** + **Лимит 120 FPS**; для дополнительного прироста на 6-ядерных CPU снизь дальность прорисовки до `60–70%` и плотность трафика/толпы до `50–65%`).
4. Нажми **ИГРАТЬ**.

### Горячие клавиши в игре

| Клавиша | Действие |
| --- | --- |
| `F9` | Оверлей производительности (FPS / Frametime / VRAM) |
| `F10` | Внутриигровое меню настроек на лету |
| `F11` | Скрыть / показать предупреждения производительности |
| `F12` | Переключить сырые отражения Ray Reconstruction (`LARP_RR_RAW`) |
| `F7` | Переключение вида от первого лица |
| `Alt + Enter` | Переключение оконного / безрамочного режима |

---

## Структура проекта

```text
apps/larp/           — исполняемый бинарник ядра (leek_build.exe)
crates/larp-gpu/     — DirectX 12 рендер, стриминг текстур, DLSS/FSR/XeSS, управление VRAM/RAM
crates/larp-hle/     — HLE-подсистемы (DirectStorage, аудио, ввод, настройки)
crates/larp-shader/  — транслятор и кэш шейдеров
launcher/            — десктопный Tauri v2 + TypeScript лаунчер (Leek Build Studio)
installer/           — автономный Windows-установщик (LeekBuild-Setup.exe)
website/             — исходник сайта leekbuild.site
```

---

## Сборка из исходников (Windows x64)

Требуются: **Rust (stable)**, **Node.js 20+**, **MSVC Build Tools** и компилятор **DXC**.

```powershell
# 1. Сборка фронтенда лаунчера
cd launcher
npm install
npm run build

# 2. Сборка ядра leek_build.exe (x86-64-v3)
cd ..
$env:RUSTFLAGS = '-C target-cpu=x86-64-v3'
cargo +stable build --release --locked -p larp

# 3. Сборка Tauri-лаунчера leek_build-launcher.exe
cd launcher\src-tauri
$env:RUSTFLAGS = ''
cargo +stable build --release --locked
```

---

## Логи и диагностика

- Лог лаунчера и игры: `%APPDATA%\app.leekbuild.launcher\logs\launcher.log`
- Конфигурация настроек: `%APPDATA%\app.leekbuild.launcher\data\7952987A\settings.ini`
- Кэш DirectStorage: `%APPDATA%\app.leekbuild.launcher\cache\dstorage\`

Обратная связь и обновления: **[@leek_channel](https://t.me/leek_channel)** · **[leekbuild.site](https://leekbuild.site/)**
