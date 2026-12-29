# V11 — аудит CPU и проверенные кандидаты

База: leek-build, 130c1e57aa74bd1dfdd884d333956c3e511e31ff, Leek Build 1.2.0.
Дата: 29 декабря 2026 года. Игра не запускалась.

## Результат и границы

Реализованы пять независимых изменений обычных CPU-путей. Все включены по умолчанию и имеют отдельные kill-switch. Они сохраняют команды рендеринга, качество, владельцев ресурсов и точки синхронизации GPU. Нового глобального счётчика на draw, нового worker pool и нового бинарного патча игры нет.

**Переход p50 с 30 к 36–42 FPS не установлен.** Для 36 FPS нужно уменьшить критический путь с 33,0 до 27,78 мс, то есть примерно на 5,22 мс; для 42 FPS — до 23,81 мс, на 9,19 мс. Микробенчмарки отдельных операций нельзя складывать и вычитать из реального кадра. Частота попадания игры в каждый из этих путей неизвестна без живого профиля. Нулевой gpu_wait выделяет CPU для исследования, но сам по себе не исключает pacing, ожидания title и вытеснение потоков.

Исходные показатели пользователя: real_fps p50 30,0; frame_ms p50 33,0; prep p50 13,8 мс; thin_wait p50 среди указанных hitch-событий 27,85 мс. Квантили разных выборок и перекрывающихся интервалов не складываются. other_title — классификация остаточного времени, а не установленный стек subrender.

## Изменения и управление

Каждый флаг читается один раз на процесс. Для A/B нужен новый процесс. Значения 0, off, false и no, включая регистр и окружающие пробелы, отключают соответствующее изменение.

| Флаг | Дефолт | Что сокращается | Где действует |
| --- | --- | --- | --- |
| LARP_OPT_RESOURCE_BORROW | ON | Arc clone/drop host texture и twin при заимствовании; лишний COM AddRef/Release на typed-key cache hit | resource.rs, draw.rs |
| LARP_OPT_RESOURCE_READ_SHARED | ON | Эксклюзивное взаимное исключение readers TEXTURES, TARGETS_AT и ADDRESSED | resource.rs, resource/read_registry.rs |
| LARP_OPT_HOST_VIEW_L1 | ON | Хэширование полного typed HostViewKey и поиск в map при повторных binds | draw/host_views.rs |
| LARP_OPT_REFRESH_BATCH_L1 | ON | Повторные map entry для одних Shadow при сборке Batch | host/refresh_index.rs |
| LARP_OPT_TOUCH_STREAM_MERGE | ON | Разрастание и сортировка соседних перекрывающихся/касающихся TouchRanges | host.rs |

Полный контроль V11: все пять переменных равны 0. Настройки V4–V10 остаются самостоятельными. Все пять имён добавлены в RUNTIME_ONLY; тест проверяет идентичность blob/manifest при переключении по одному и вместе, верхний/нижний регистр имени и несколько значений. Неизвестные похожие имена с суффиксом по-прежнему влияют на identity.

### Заимствование ресурса

host_resource раньше вызывал hosted даже для уже заполненного immutable OnceLock. hosted клонировал Arc host texture и, когда он есть, lazy twin; host_resource возвращал ссылку и тут же освобождал эти клоны. Теперь уже созданная текстура читается прямо из OnceLock. Null и BUFFER сохраняют None, первый make, отказ создания и все уведомления идут прежним медленным путём.

typed_view_key теперь переносит Cow: заимствование для идентичности на новом пути и прежнее владение на контрольном. На descriptor miss made_typed_view переводит Cow в собственную COM-ссылку перед публикацией слота. На hit дополнительная COM-ссылка не создаётся. Заимствование живёт в пределах текущего разрешения view; удержание ресурса title/list, необходимое уже для старого host_resource, сохраняется. Новое заимствование нигде не сохраняется в State или TLS.

### Совместные чтения реестров

ReadRegistry выбирает настоящий исходный Mutex в контроле и RwLock в кандидате. Чтение и pinning происходят под guard; insert/remove требуют write guard. Нет TLS с незащищённым адресом и нет нового протокола поколений.

current_target по-прежнему проверяет текущую запись PLACED_TEXTURES и возвращает Arc pin для placed target. Сохраняется порядок TARGETS_AT → PLACED_TEXTURES. Удаление из реестров предшествует освобождению Resource; регистрация/удаление anchors остаются эксклюзивными. Проверки shape и формата не кэшируются и не обходятся. Шесть readers совместимы, writer исключён; стресс одновременно заменяет записи и держит старые Arc после снятия guard.

texture_at_cache уже ограничен 16 384 weak-записями, на этой машине использует compact limit 14 336; tombstone проверяется и после Weak::upgrade, raw handoff имеет отдельный pin и отказывает при TLS teardown. Добавлять второй кэш raw Resource без pinning было бы небезопасно; такой кэш не введён.

### Два ограниченных локальных кэша

HostViews содержит прежнюю map и 32 набора по два way. В L1 попадают только typed views. Динамические raw slices часто уникальны и в первом измеренном варианте вытесняли материаловые текстуры: смешанный вариант замедлялся и был отвергнут. Финальная схема оставляет raw lookup прежней map. Hit сверяет весь ключ, включая heap, resource, Some/None и все десять слов description.

insert обновляет оба way при overwrite. clear очищает L1 вместе с map; retain сначала отзывает все L1 entries. Это охватывает reset, tables_done и rollback_table_slots до возврата слотов/освобождения holds. Обычные title epochs не требуют инвалидирования: descriptor неизменён и его ресурсы/слоты всё ещё принадлежат тому же recording. У кэша нет дополнительных Arc/COM-владельцев, объём фиксирован — 64 записи на State.

RefreshIndex содержит 16 наборов по два way и исходную map. Ключ — полный указатель живого Arc<Shadow>; значение — индекс Gathered. Vec reallocation не меняет индексы. Успешный take_pending инвалидирует все cached indices после swap_remove и исправления moved entry; flush очищает их до drain. После неуспешного поиска лишней очистки нет. Число записей фиксировано — 32 на submit Batch. Первый вариант с восемью direct-mapped slots оказался нейтральным и заменён по результатам бенчмарка.

### TouchRanges

Если контейнер уже Many, новый диапазон объединяется с последним только при пересечении или касании. Это заменяет два множества их точным объединением; порядок первой видимой версии байтов здесь не участвует. Разрывы сохраняются, окончательный join_ranges остаётся прежним. Флаг читается один раз на Touch::of, не на каждый диапазон.

**Touch::of находится после prepared.** Это уменьшение общей CPU-работы построения queue dependencies, а не доказанное сокращение prep_ms. Построение уже ленивое: при отсутствии противоположных flights используется FlightTouch::Pending, поэтому эффект зависит и от активности очередей.

## Аудит оставшихся путей

### Thin и bind

bind_heaps уже пропускает совпадающий набор heaps и не публикует неполное состояние при отказе. host_roots и host_pipeline устраняют повторные SetRootSignature/SetPipelineState. Sent учитывает list, indirect/texture/RT epochs и сбрасывается после foreign passes. Дополнительное подавление D3D12 вызовов без этих зависимостей могло бы оставить старое состояние.

ResolveOnce разделяет immutable transient inputs в пределах bind; persistent tables сохраняют синхронизированное чтение. promoted_cbv_gpu, promoted_srv_gpu, promoted_table_view_slot и bundle paths уже имеют отдельные кэши по поколениям, readiness checks и удержаниям. Пропуск чтения неизменённого слова не даёт права пропустить действие refresh/UAV или проверить только адрес: исходный ресурс и его готовность могли измениться.

LOCKS уже разбиты по persistent table и lane переводчика, выровнены по cache line. Reader держит одну lane только на snapshot слов и write count; создание descriptor идёт после снятия guard. Writer один раз берёт все lane изменяемой таблицы на rewrite, а повторные table_writing используют LOCKED mask. Замена этого протокола на чтение без lock потребовала бы нового доказательства согласованности payload и write count.

READY защищает очередь/chunk handoff, не каждый draw. WORKER_QUANTUM=1 означает проверку уступки после chunk; handoff нужен для перехода от background к required recording, не для произвольного разделения одного открытого command list между workers. carriers уже ограничивают words/segments, учитывают kind/tail/Alone/dependencies. Уменьшение кванта не разделит тяжёлый list, а увеличение может задержать required работу. Без per-list CPU timings scheduler не перенастраивался. Шесть thin workers и demand priority сохранены.

### Prep, snapshots, card и uploads

run_deferred собирает refreshes в Batch по Shadow. Step::Run, запись title memory, GpuWrite, prelude и ожидание flight — границы видимости, через которые нельзя просто перенести refresh или выполнить все шаги параллельно. В V11 ускорен поиск Gathered; прежние границы flush, точные интервалы и Arc ownership сохранены.

take_snapshots уже вызывает wide_for_each(copy_groups(...)); группы около 1 МиБ, общий pool помогает submitter и relay. Большие копирования и find_pieces уже распределены. Batch::flush также параллелит независимые Shadow при WIDE_FROM=4. Новый пул рядом с subrender/thin добавил бы oversubscription на 6C/12T и продублировал готовый механизм. V10 snapshot union, write-watch batch и flight index сохранены.

Важное различие счётчиков: card_copies/card_barriers берутся из INLINE_CARD_COPIES/INLINE_CARD_BARRIERS. Их инкрементируют card_constants, card_constants_at и card_srv_padded при записи inline bind snapshots. Значения около 39/78 не означают 39 вызовов Host::card_before на submitter. Эти snapshots нужны в конкретной точке списка; между ними могут быть GPU producers, а следующий draw читает результат. Собирать все before/after через такие draws нельзя.

В card_before уже записываются все dirty uploads, затем один ResourceBarrier для собранной пачки, затем hash passes. finish_sync тоже отправляет returns одной пачкой. Дизъюнктные dirty/copies объединяются в command list; пересечения сохраняют отдельный ExecuteCommandLists для implicit decay COMMON. plan_card_order, declared writes и queue waits нужны для порядка, а не являются свободно удаляемыми накладными расходами.

Close уже уходит в closer при допустимом состоянии; submitter добирает хвост в обратном порядке и join перед отправкой. Бездоказательный перенос/пропуск Close может отправить открытый list. card_declared/close_state сохраняют locks, необходимые для публикации и повторных списков.

heap_send, pieces_send и small_send уже защищены queued/waiting gates; heapfeed имеет shards, generation cut и сортировку/коалесцирование с порядком пересечений. copyback::behind выходит при пустой работе, собирает texture barriers и исполняет их пачками. Изменений ради редких O(N²) наборов не добавлено.

### Subrender, hooks и HLE

| Настройка | Фактический дефолт | Решение V11 |
| --- | --- | --- |
| LARP_SUBRENDER_DEFER_WAKE | ON, при установленных byte-verified prerequisites | Сохранён |
| LARP_SUBRENDER_SKIP_YIELD | OFF | Оставлен opt-in: меняет scheduling и CPU-давление |
| LARP_OPT_SUBRENDER_BALANCE | OFF, только ≤12 effective frame threads | Оставлен opt-in: ограничивает новый +1 boost только при translator wait; выигрыш требует реального перекрытия |
| LARP_SUBRENDER_LPT | Dynamic | Сохранён |
| LARP_LPT_HOIST_DEP | cap6, дополнительно workers−2 | Сохранён |
| LARP_SUBRENDER_BOOST_PRIORITY | above, +1 на critical task | Сохранён; wave boost отдельно opt-in |
| LARP_OPT_FENCE_BACKOFF | OFF | Оставлен opt-in: экономит spin после промахов, но может ухудшить короткие ожидания |

На 12 effective logical processors subrender по умолчанию выбирает шесть workers. TRACK_CACHE уже имеет 4096 slots, не 64; VIEW_CACHE имеет 64. Они кэшируют стабильные адреса backing storage, а shadow_view каждый раз копирует актуальные 32 байта исходного view. Конфликты 64 slots вызывают lookup в 64 sharded RwLock maps, но без реальных адресов и hit/miss counts нельзя объявить их причиной половины hitch-событий. Новое увеличение кэша ради искусственных коллизий не сделано.

lpt_schedule_wave уже выбирает ограниченный winning prefix без полной сортировки. Worker pop держит title queue mutex, проверяет readiness dep_sem, NULL sentinels и кредиты; fast pop использует revision-bound prefix bound. lpt_exec_task измеряет EMA, вычитает blocked time у split consumers и сохраняет producer-before-consumer правила. Удаление semaphore reads, волновых барьеров или clocks EMA изменило бы scheduling, а не только его стоимость. Byte checks retail 1.0.2.1 не изменены.

fence_wait_detour на fast hit читает fence и увеличивает счётчик; clock нужен только diagnostics wait, блокирующая ветвь использует WaitOnAddress с повторной Acquire проверкой и timeout safety net. wcdemand hooks делегируют GPU модулю: подходящие alloc/free действительно берут LIVE mutex, вызывают VirtualAlloc/VirtualFree и измеряют их время даже в обычной сборке. Это не пропущенный бесплатный syscall: bookkeeping защищает страницы общих соседних allocations, commit/decommit обеспечивает память на машине с 16 ГБ. Уже имеющиеся commit/decommit counters нужны, чтобы отличить эту стоимость от subrender; данных этих counters в исходной выборке нет.

XMemAllocDefault registry уже разделён на 32 shards; VirtualQuery в lazy pool handler относится к fault/remap, не к каждому draw. kernel REFUSED mutex относится к отказам импорта. Audio имеет 64 input stripes и locks отдельных voice/ring; lock timing в command path диагностический. GameInput locks и clocks относятся к host polling/input state, не к каждому render draw. DirectStorage имеет scheduler/IO locks и bounded workers; clock в yield_to_translators при cap=0 остаётся небольшим резервом на IO job, не доказанным расходом каждого обычного кадра. В этих местах нет основания менять корректность memory/input/audio ради обещания FPS.

### Inline compute v2 и graphics bind

Оба тумблера остаются opt-in. enabled требует точного значения 1, unified ABI planner и promotion. Они не меняют базовый translation shader-key, но создают отдельные DXIL/PSO варианты. Каталог: inline-v2-native-2; CacheKey namespace shader.inline-v2.native, version 2. Identity включает исходный container, base DXIL/ABI, settings/rules и fingerprints CPU binding/derivation source; cache_key также включает Choice, ABI результата и moves. Decode проверяет checksum, container size/digest и ABI; validate/PSO creation имеют отказ и fallback.

**Это не общий обход t252.** inline_v2 прямо оставляет старые t252 paths непрозрачными. Переносятся выбранные native fixed-space2 bindings: descriptor-table carrier заменяется packed root words. Можно убрать создание/копирование promoted bundle и финальный table bind для выбранных ресурсов; resolver, ordered readability/UAV actions, refresh/copies и lifetime holds остаются. Число сэкономленных операций зависит от Selected Choice и доли принятых pipelines; миллисекунды CPU/GPU из кода не следуют.

Исключаются replacements/rules/special memory/RTAS/fault paths, half/indexed views и неподдержанные shapes. Graphics требует допустимую пару VS/MS + optional PS, общий бюджет ≤64 root DWORDs, отсутствие запрещённых stores; linker может отказать. План ограничен VIEW_INPUTS; ABI декодирует increasing dense tail. Tokens::write и staging checks полагаются на это декодирование. Конкретный воспроизводимый дефект inline_bind при аудите не найден; отдельной правки нет.

Включение в общий default или рекомендация launcher preset пока не обоснованы. Экспериментальный UI toggle возможен только с явным opt-in, restart, сохранением fallback и сбором Selected/refusal/derived-compile метрик; остаются визуальная проверка и аппаратные замеры. В V11 launcher не меняется. Из-за fingerprint draw.rs новые сборки могут перестроить именно derived inline cache, сохраняя базовые 25 904 программы. Rebuild также меняет executable hash startup manifest — это отдельная identity.

## Метод измерений

Измерения — CPU kernels, не игровой benchmark. scripts/tests/v11-cpu-bench.ps1 компилирует отдельный Rust harness с opt-level=3. Harness подключает production ReadRegistry, HostViews и RefreshIndex; KeyHasher, Reuse, TouchRanges и join_ranges извлекаются прямо из текущих исходников. Алгоритмы не заменяются имитацией, assert/checksum проверяет одинаковый результат control/candidate.

Одна модельная frame содержит суммарно 8192 или 16384 draws, разделённых между 1 или 6 threads. Threads и исходные keys создаются до измеряемого барьера; sample содержит 32 frames для registry, 64 для Arc/HostViews и 256 для коротких RefreshIndex/TouchRanges. Первые восьмикадровые samples давали нестабильные короткие шестипоточные результаты; длительность увеличена до финального измерения. Сохранены и короткая серия, и финальная длинная. Два разогревочных A/B pairs исключены, затем семь samples с чередованием порядка. Нет параллельной сборки, игры и capture. Registry использует 256 entries и восемь запросов/draw; это заданная нагрузка, а не установленная частота вызовов alias_of в игре. HostViews: шесть material textures с группами по восемь draws и два меняющихся raw slices; map очищается на frame. Refresh: восемь references/draw и границы flush каждые 256 draws. Touch: повторные/смежные интервалы с настоящими разрывами и окончательным join.

Arc workload отдельно обозначен surrogate: 256 shared host identities, две общие scene textures и material textures, twin у 1/16 identities. Измеряется refcount часть заимствования; это не время полного host_resource, D3D12 драйвера или всего bind. Сам cold/warm host_resource и typed descriptor path проверены на настоящем WARP.

Финальный хост: Ryzen 5 5500, 6C/12T, около 16 ГБ RAM, Windows 11 Pro 10.0.26200; Rust 1.98.1, x86_64-pc-windows-msvc. Все значения ниже — медиана времени kernel на одну модельную frame, мс, контроль → кандидат.

| Kernel | Потоки | 8192 draws | 16384 draws |
| --- | ---: | ---: | ---: |
| ReadRegistry | 1 | 0,743 → 0,776 | 1,517 → 1,468 |
| ReadRegistry | 6 | 9,724 → 3,942 | 17,428 → 7,944 |
| Arc borrow surrogate | 1 | 0,386 → 0,135 | 0,779 → 0,223 |
| Arc borrow surrogate | 6 | 0,493 → 0,037 | 1,023 → 0,070 |
| HostViews typed L1 | 1 | 1,274 → 0,903 | 2,611 → 1,880 |
| HostViews typed L1 | 6 | 0,292 → 0,216 | 0,548 → 0,396 |
| RefreshIndex | 1 | 0,215 → 0,196 | 0,452 → 0,403 |
| RefreshIndex | 6 | 0,060 → 0,056 | 0,117 → 0,102 |
| TouchRanges | 1 | 0,120 → 0,054 | 0,230 → 0,099 |
| TouchRanges | 6 | 0,040 → 0,023 | 0,073 → 0,038 |

Диапазоны всех семи samples для 16384 draws (мс):

| Kernel / потоки | Контроль min–max | Кандидат min–max |
| --- | ---: | ---: |
| ReadRegistry / 6 | 16,895–18,500 | 6,501–8,221 |
| Arc borrow surrogate / 6 | 0,980–1,088 | 0,067–0,081 |
| HostViews typed L1 / 6 | 0,518–0,588 | 0,349–0,432 |
| RefreshIndex / 1 | 0,429–0,494 | 0,393–0,425 |
| RefreshIndex / 6 | 0,111–0,120 | 0,100–0,115 |
| TouchRanges / 1 | 0,228–0,235 | 0,097–0,114 |
| TouchRanges / 6 | 0,063–0,079 | 0,033–0,043 |

Совместные чтения выигрывают на шести readers; в одном потоке при 8192 draws медиана стала хуже примерно на 4,4%, диапазоны перекрываются. Это изменение предназначено для contention, а не гарантированного ускорения любого одиночного lookup. RefreshIndex и TouchRanges дают небольшую абсолютную экономию: около 0,049 и 0,131 мс в соответствующих однопоточных kernels при 16k draws. Они сами по себе не решают цель prep<8 мс. Большой коэффициент Arc surrogate относится только к удалённым refcount операциям.

Для submit-оптимизаций основная строка — один поток. Шестипоточная строка показывает масштабирование независимых CPU containers, а не наличие шести submitters в игре. Частоты CPU, фоновые задачи и Windows scheduling не зафиксированы; сохранены все семь samples и диапазоны. Одиночные выбросы не отбрасывались.

## Проверки

Все команды выполнены через Windows PowerShell 5.1.26100.5761 с CARGO_TARGET_DIR=E:\leek-test-target, TEMP=TMP=E:\leek-temp и CL=/utf-8; Cargo — --locked --offline.

| Команда / режим | Наблюдаемый итог |
| --- | --- |
| cargo test -p larp-gpu --lib, пять флагов =1 | 2810 passed, 0 failed, 85 ignored |
| То же, пять флагов =0 | 2810 passed, 0 failed, 85 ignored |
| cargo test -p larp-hle --lib | 710 passed, 0 failed, 6 ignored |
| cargo test -p larp --bin leek_build subrender:: | 67 passed, 0 failed |
| То же, hooks:: | 36 passed, 0 failed |
| cargo check -p larp --bin leek_build | exit 0 |
| cargo build -p larp --bin leek_build, dev | exit 0 |
| leek_build.exe shader-key, все пять =0 и =1 | 683148c121b73f9a, programs 25904 в обоих случаях |
| shader-key --diff crates/larp-shader/translation --require-equal, =0 и =1 | оба exit 0, тот же ключ и число |
| WARP: все 32 сочетания новых флагов | 64 дочерних прогона: snapshot early=0 и =1 |
| WARP: все новые OFF/ON, DYNAMIC_BLOCKS=1 | ещё 4 дочерних прогона |
| scripts/tests/v11-cpu-bench.ps1 | opt-level=3, 140 scored A/B pairs, равные checksums |
| git diff --check; защищённые исходники | без ошибок whitespace; изменений protected sources нет |

Матрица WARP выполнена без skips. В каждом из 68 children проверены native sampler GPU readback (64 точных float, всего 4352), 1 МиБ snapshot, создание native typed SRV через State::held_view, 16384 повторных bind без новых holds/grants, rollback и возврат слотов, 131088 одинаковых host_resource pointers от шести readers, а также 16384 последовательности настоящего Batch take_pending/reinsert и финальный flush. Новый typed-cache fixture проверяет native descriptor creation/metadata и ownership; GPU sampling в общем fixture проверяет отдельный sampler path, не изображение игры.

Новые CPU tests дополнительно сравнивают cache/control на шести recorders, полные ключи и overwrite, reset/retain/reuse, readers вместе и writer отдельно, concurrent replacement/pinning и освобождение последнего Arc, union интервалов против прежнего sort/join. Сохранён существующий exhaustive TouchRanges test. Тесты, помеченные ignored, не объявляются пройденными; WARP запущен явно отдельной матрицей.

Сохранились warnings о неиспользуемом mip_early::Batch::extend и non_contiguous_range_endpoints в rrraw tests. Linker сообщает о создании import library/.exp; build завершён успешно. Аппаратные игровые NVIDIA/AMD render/visual/motion прогоны не выполнялись; перечисление пяти adapter profiles в shader-key не является такой проверкой.

SHA256 проверенного dev leek_build.exe: 75284a7c9306c35bd9d556135f4c66519edd610c1810b0120cf3e308fe0a5372. SHA256 installer/Cargo.lock до и после задачи: a31ccfc3c17539b35c4c83c4bac5f294f37c86e7eb3f05d296c09d20a5edb110 (совпадает). Это hash бинарника и отдельного lock-файла, не translation key.

Исходные логи: final-v11-gpu-0/1.log, final-v11-hle.log, final-v11-subrender.log, final-v11-hooks.log, final-v11-check.log, final-v11-build.log, final-v11-key-0/1.log, final-v11-key-diff-0/1.log, final-v11-warp-matrix.log и children logs. Финальные CPU samples: final-v11-cpu-bench-long.csv; короткая серия сохранена отдельно.

Независимый агентный review запрошен, включая повторную попытку только на чтение финального diff. Провайдер отклонил оба вида делегации с 403; независимого заключения нет. Выполнен собственный разбор lock ordering, lifetime, всех мутаций кэшей, guards и diff.

## Сохранённые инварианты и оставшаяся проверка

Защищённые crates/larp-shader, shaders и корневой Cargo.toml не изменены. Версия workspace остаётся 0.1.0. Исходная чужая правка installer/Cargo.lock сохранена байт в байт. Defaults thin=6 на 6C/12T и adaptive mip OFF, MIN_BATCH=64, V4–V10 и retail byte checks сохранены. Новые сообщения/комментарии не добавляют запрещённый бренд. Игра, установленная копия, cache preparation, push и публикация не выполнялись.

DYNAMIC_BLOCKS остаётся opt-in: list_batch резервирует 256/512 вместо небольшого normal grant только после признака busy и при >75% свободных слотов; при отказе остаётся smaller fallback. take/clear_range_count, bounded failed-search memo, dynamic owner pinning, rollback и release_batch покрыты имеющимися тестами и WARP. Однако unused tails живут до retirement recording и могут уменьшить запас соседних списков; доказательства выигрыша и отсутствия регрессии реального heap pressure нет. V11 не расширяет default.

Окончательное игровое решение остаётся за A/B пользователя на том же маршруте с тёплым кэшем: все пять 0 против всех 1, затем отдельное отключение каждого. Нужны real frame p50/p95/p99, hitch/min, nested prep phases и per-list thin timings; captures для визуальной проверки выполняются отдельно от scored runs. Сравнить CPU stacks/runnable time subrender/thin/submit и wcdemand commit/decommit counters. Без этого нельзя объявить устранёнными other_title hitches или достигнутыми thin_wait<18, prep<8 и 36–42 FPS.
