# V9: CPU contention audit and bounded descriptor caches

Дата: 29 декабря 2026. База: ветка leek-build, 1f98811d92d0c8fc27c4949d4f9ee2f33e1eb7ed, приложение 1.2.0.

## Результат и предел доказательства

Реализованы три независимые оптимизации реестра дескрипторов. В проверяемой нагрузке на 256 повторяемых view новый кэш уменьшает число обращений к глобальному реестру со 32 768 до 256, то есть на 99,22%. При шести одновременных читателях того же набора: со 196 608 до 1536, также на 99,22%. При шести параллельных создателях одинаковых view intern-кэш уменьшает число эксклюзивных захватов с 98 304 до 4 974, то есть на 94,94%. Для оставшихся промахов проверена возможность шести одновременных читателей с исключением писателя.

Это доказательство сокращения операций и корректности на описанных нагрузках. Оно не является измерением игрового FPS, thin_wait или prep. Игра по заданию не запускалась. Утверждать, что медиана 40,5 мс или пик 103,8 мс уже устранены, оснований нет. Для причинного разбора последнего добавлены три отсутствовавших таймера pre_prep.

## Реализованные флаги

Все три флага runtime-only, по умолчанию включены, отдельный kill-switch =0. Значения считываются через OnceLock; чтений окружения на каждом draw нет.

| Флаг | Изменение | Контроль =0 |
| --- | --- | --- |
| LARP_OPT_VIEW_CACHE_512 | 256 TLS-наборов по два way, максимум 512 записей; полные index + generation, MRU внутри набора | Старый direct-mapped кэш на 32 записи |
| LARP_OPT_VIEW_READ_SHARED | VIEWS использует RwLock; lookup, pool_view_keys и проверка depth UAV берут shared guard | Эти чтения берут exclusive guard; сериализация сохраняется |
| LARP_OPT_VIEW_INTERN_L1 | 128 TLS-наборов по два way для полного View -> index + generation; повторный descriptor write не захватывает VIEWS | Обычный entry под эксклюзивным guard |

Существующий LARP_OPT_VIEW_L1=0 по-прежнему выключает кэш чтения целиком. Intern-кэш от него независим. У =0 для shared reads тот же эксклюзивный порядок доступа, но примитив уже RwLock, а не прежний Mutex; это не побитовая эмуляция стоимости старого Mutex.

Кэши хранят описания, а не ссылки на GPU-ресурсы. Каждый hit проверяет Acquire-загрузкой опубликованное поколение. forget, освобождение counter-resource и вытеснение ownerless entry отзывают поколение до изменения реестра. При wrap поколений индекс навсегда остаётся некэшируемым. Отсутствующая страница LIVE_VIEWS означает промах. Compact constants, placed shapes, frame names и mip handles сохраняют существующие пути и правила жизни.

TLS-массивы выделяются лениво и имеют фиксированную верхнюю границу. Начальное выделение read-cache вынесено за пределы guard реестра. Никаких новых COM-вызовов, GPU barriers, flush или ожиданий в рабочем пути не добавлено. Новый intern hit выполняет hash полного небольшого описания, сравнение максимум двух кандидатов и проверку поколения. Холодные уникальные view могут не выигрывать от этого кэша; флаг позволяет измерить это отдельно.

Новые TLS-кэши используют try_with: если другой thread-local destructor обращается к дескриптору уже после уничтожения кэша, lookup/entry выполняется через реестр. Отдельный regression-тест принудительно задаёт такой порядок разрушения TLS и проверяет оба fallback.

## Аудит пяти направлений

### 1. Глобальные блокировки и дескрипторы

- VIEWS действительно имел один Mutex для чтений registry_view и для entry/forget. Однако не каждый draw попадал в него: compact records и старый L1 уже обходили реестр. Старый L1 был direct-mapped на 32 слота, а не линейным сканом. V9 устраняет подтверждённый thrashing при более широком рабочем наборе и повторные записи-интернирования, затем допускает совместное чтение оставшихся промахов.
- Предлагаемый TLS-снимок SHADER_HEAPS **уже есть в исходном HEAD**: ShaderHeaps::snapshot, HeapSnapshot, with_ranges, Acquire generation, refresh под read lock, защита от wrap. shader_slot пользуется им. Повторно не реализован.
- Оставшиеся SHADER_HEAPS.read нужны для BatchHeap::resolve и release_dynamic(_batch). Там под lock закрепляется Arc<HostHeap> или подтверждается жизнь адреса heap перед разыменованием. Простая замена на снимок сырых адресов нарушила бы защиту от уничтожения/reuse. remake_batch уже переиспользует последний materialized heap с проверкой generation, release_dynamic_batch группирует освобождения.
- HostHeap::next остаётся эксклюзивным аллокатором dynamic slots. В базе есть dynamic_batch и SingleSlots, а также batch release. Его защиту нельзя снять, не сохранив атомарное выделение и снятие kept resources перед повторной выдачей диапазона.
- В draw остаются глобальные HEAP_PASS и HEAP_PICKS. Это проход по heap один раз на frame stamp с инкрементальными buffer_changes/ended_in/stage changes; первый проход и переполнение журналов приводят к полному скану. Другие списки могут отложить долг до settle_before_close. Это реальный кандидат на straggler, но не lock на каждом draw: heap_tables и first_use ограничивают входы. Изменение без трассы могло бы сломать видимость обновлений буферов.
- В pipeline/host.rs ROOT_CACHE берётся при создании root signature, а не на каждом draw. FirstBind использует striped lock только до успешного первого bind. При приведённом making≈0 и pso_wait≈0 переписывать эти пути как основной FPS-фикс не обосновано.
- RootSignature в root.rs хранит immutable serialized blob и не имеет Mutex/RwLock. Найденный DescriptorRing находится в rrraw/energy.rs: его Mutex выдаёт/возвращает слот helper-pass для raw reflections, а не обслуживает каждую титульную descriptor table. Carrier из allocators::carrier также нельзя принимать за общий lock всех draw: этот owning-list API пока используется standalone-тестами; production thin передаёт владение списком через recording/carrier chain.
- resource.rs: PLACED_TEXTURES, TEXTURES, TARGETS_AT и per-resource make_lock существуют; layout cache уже шардирован. Их работа связана с разрешением/созданием/жизнью ресурсов. V9 не вводит сырых указателей или lock-free lifetime вместо этой защиты.

### 2. D3D12 COM, таблицы и barriers

- Sent::set уже сравнивает SRV/CBV/UAV/table root arguments. Sent::constants пропускает одинаковые значения и отправляет только изменившийся диапазон dword. Повторно не реализовано.
- input_buffers уже проверяет list.refresh_key, stage::buffer_seq, frame и набор используемых vertex slots; сохраняет host copies и не вызывает IASetVertexBuffers/IASetIndexBuffer для стоящего состояния. Удалять обновление при изменившейся эпохе только из-за равенства title-адреса нельзя: host GPU address мог смениться.
- Fixed replay откладывает targets/viewport/scissor до реального draw; RTV/DSV записываются с учётом захваченного содержания descriptor, foreign passes и carrier segments. Дополнительная элизия OMSetRenderTargets только по числовым handles небезопасна при перезаписи descriptor или foreign pass.
- tablefill.rs декодирует/кэширует layout и сообщает о заполнении; нативные копии и слоты находятся в descriptor/host.rs и draw.rs. В базе уже есть content-addressed TransientTableCache, полные snapshot keys, scope/list/live/moved/published epochs и revalidate при streaming. Есть persistent tables, byte_views и own_table_cache. Ещё один общий table cache дублировал бы существующие механизмы с новым риском инвалидации.
- HostHeap::copy_bundle уже объединяет смежные source slots; для одного run вызывает CopyDescriptorsSimple, для нескольких — CopyDescriptors, пакетами до 64. Это не оставленный по одному COM-вызову на slot путь.
- barriers.rs уже coalesce/dedup/subsume global barriers, объединяет независимые batches, сохраняет границы зависимых transitions и переиспользует scratch. Переход A->B->A не является основанием удалить barriers: они могут выражать доступ/порядок, DISCARD, split и subresource semantics. Новых speculative barrier elisions нет.
- Основной титульный путь barriers.rs использует enhanced Barrier через List7; это не неагрегированный поток одиночных legacy ResourceBarrier. Отдельные legacy barriers принадлежат своим helper/resource-state сценариям.
- Часть найденных Mutex в tablefill/barriers относится к отчётам/diagnostics. tablefill::since, например, снимает дельты счётчиков для отчёта, а не сериализует каждый fill.

### 3. Что измеряют pre_prep и prep

HITCH_PRE_PREP начинается **после** захвата submission lock и заканчивается перед основным prep. Время ожидания самого lock — отдельное submit_lock_ms. Внутри pre_prep находятся prepare_copies, возможные settle/relay waits, tick, pool reset, sweep, make_waiting, slotfree, queue/setup ordering, object_send и shadow::preparing. pre_plan_ms и pre_views_ms покрывали только два подучастка.

Синхронные sweep/полный stage scan, reset с drain обоих queues или object uploads способны задержать этот интервал; в нём также может быть ожидание предыдущей работы. В предоставленных агрегатах нет покадровой разбивки этих участков и стеков задержанного кадра, поэтому конкретную причину 103,8 мс установить нельзя. Нулевая медиана gpu_wait/residency не исключает редкого выброса.

Добавлены поля существующего LARP_LOG_HITCH_DETAIL=1:

| Поле | Что покрывает |
| --- | --- |
| pre_blocked_ms | начальный settle/relay участок после планирования |
| pre_sweep_ms | tick, pool reset, sweep/sweepfree, включая вызванные там ожидания |
| pre_objects_ms | object_send до основного prep |

При выключенном detail новые clocks/atomic counters не выполняются. Это диагностика под существующим флагом, не отдельная оптимизация и не заявленная экономия времени. Подучастки всё ещё не покрывают абсолютно каждый такт pre_prep: slotfree, ordering и служебная работа остаются в остатке.

| Существующая метрика | Границы/содержание |
| --- | --- |
| prep_setup_ms | начало prep -> setup_done: storage/reserve, ранние sends, asking write-watch и повторные проверки; async settle вычитается |
| prep_refresh_ms | setup_done -> refreshed: run_deferred, preludes, refresh flush, snapshots, связанные проверки; async settle вычитается |
| prep_send_ms | refreshed -> prepared: поздние sends, card work, close |
| prep_watch_ms | ask_once, включая повторные asking после ожидания |
| prep_lists_ms | участок подготовки списков, ограниченный существующим Work::Lists |
| prep_snapshots_ms | shadow::take_snapshots |
| prep_textures_ms | texture_send после refresh |
| prep_heap_ms | ранний и поздний heap_send, суммируются |
| prep_card_ms | card_before |
| prep_close_ms | finish_pending_close в обратном порядке |

HITCH_PREP = prepared - started, с вычитанием учтённых settle для async пути. prep_setup/refresh/send — разбиение, а Work-поля — вложенные подучастки: складывать всё вместе нельзя. Batch уже индексирует refreshes по Shadow, группирует exact ranges и параллелит большой flush. В V9 нет недоказанной подмены этих обновлений пропуском работы.

### 4. Thin scheduling и stragglers

- carriers::plan группирует свободные recordings в guest order; target = clamp(free_words / parts, run_words, max_words). В production parts = LIVE_WORKERS + 1, включая submitter. Сохранены run_words=1536, max_words=8192, max_segments=32, ограничения kind/tail, Alone и зависимостей.
- Один уже начатый recording нельзя произвольно разделить между одновременно пишущими command list потоками. Word count — эвристика CPU-стоимости: одинаковые words могут требовать разного resource resolving, native descriptor создания и heap-pass работы. Поэтому количество draws само по себе не предсказывает время самого тяжёлого recording.
- Сохранено шесть переводчиков для 12 logical / 6 physical cores; код выбора threads и LARP_THIN_THREADS не изменён.
- LARP_THIN_SPIN_US по умолчанию **0**, максимум 200 мкс; одновременно разрешены не более двух spinners. Worker может ждать новую порцию работы через Condvar. Это event wake, а не Sleep с фиксированным 15-мс tick; объявлять каждый wake задержкой 1–15 мс без ETW нельзя. Повышение spin на 6C/12T может отнять CPU у title threads.
- READY/Recording::Inner защищают очередь и отдельный recording, а не каждую команду всех потоков. Есть claim/steal, premark required, приоритеты, prefix flush, отдельные waiters и atomic progress. В finish submitter сначала забирает доступную работу, затем закрывает parked tails и только затем ждёт.
- HITCH_THIN_WAIT — весь интервал завершения batch минус prefix send: close/front work, inline translation submitter-а, помощь в sealing, ожидания и собственная служебная работа. Это не счётчик только Condvar sleep и не сумма чистых затрат D3D12 draw.
- Счётчики накапливаются по завершённым submissions между presents; возможны несколько submitters и перекрывающиеся интервалы. thin_wait=40,5 мс при frame≈36,7 мс не доказывает один 40,5-мс последовательный блок на критическом пути.

Изменений scheduler/default spin/allocator reset нет: без per-list timings такой тюнинг был бы экспериментом. V9 снижает общую причину contention, не меняя порядок команд и правила владения carrier.

### 5. Скрытые флаги

| Флаг | Инженерный вердикт |
| --- | --- |
| LARP_INLINE_COMPUTE_V2 | Оставить opt-in. Уменьшает descriptor-table работу только для принятых native fixed-space2 bindings; меняет производный DXIL и host ABI/root layout, валидирует/линкует варианты. Возможны затраты создания вариантов и отказы eligibility. Это не бесплатный runtime toggle для всех shaders. |
| LARP_INLINE_GRAPHICS_BIND | Оставить opt-in. Аналогичная поздняя специализация пары graphics stages с бюджетом root dwords и fallback. Нужны отдельные визуальные проверки и данные Selected/refusal, а не включение ради общего CPU FPS. |
| LARP_MIP_EARLY | Оставить opt-in. Выносит запись части CPU texture uploads в helper; не сокращает работу steady-state draw. Порог 256 ops, минимум 32 eligible uploads, максимум 256 uploads/4096 regions; принимаются только свежие изолированные COPY_DEST. Late/busy/conflict возвращаются на исходный путь, submitting thread остаётся единственным отправителем. На шести ядрах helper конкурирует за CPU. |
| LARP_WARM_SIBLINGS | Оставить opt-in. Предсказывает ограниченные base PSO по прежней draw history, не ускоряет готовый draw. SIBLING_LIMIT=128, режим Auto и headroom guards; цена — память и compile CPU при startup/loading. При pso_wait med=0 и making>0 один раз нет доказательства steady-state пользы. |

Все перечисленные старые флаги уже runtime-only в manifest. Inline-v2 хранит **отдельные** производные варианты inline-v2-native-2 с ключом по source pass, settings, rules, container, base DXIL, ABI и выбранным moves; validate/decode проверяют container/checksum/ABI. Поэтому включение не требует менять базовый shader-key или 25 904 native programs, но может создавать новые derived shader/PSO blobs. Не следует обещать отсутствие компиляции/побитово одинаковые pipeline blobs. Mip-early и sibling scheduling не меняют перевод shader. Их дефолты V9 не меняет.

Runtime-only означает равенство manifest identity при переключении флагов **в одном и том же бинарнике**. Сам rebuild меняет executable hash, поэтому startup warm manifest может быть пересоздан даже при прежнем translation key. Это отдельный слой кэша.

## Проверки

Все cargo-команды выполнялись с CARGO_TARGET_DIR=E:\leek-test-target, TEMP=TMP=E:\leek-temp, CL=/utf-8, --locked --offline; release не запускался.

- Контроль исходной базы: larp-gpu 2778 passed, 0 failed, 85 ignored.
- Новые тесты: совпадение lookup результатов, thrashing старых 32 slots, два way и eviction, полный generation key, wrap, ownerless eviction, шесть одновременных readers, шесть producer TLS и release/reuse через counter-resource, runtime A/B routing, manifest identity, сброс новых таймеров на interval.
- Отдельная конфигурация с LARP_OPT_VIEW_L1=0 и LARP_COPY_SIMPLE_FAST_WRITE=0 подтверждает, что intern-only сохраняет liveness, отзыв поколения и повторное использование слотов без старых оптимизаций.
- WARP: production create_sampler -> pending/lazy replay -> overwrite -> CopyDescriptorsSimple title path -> другой heap -> native compute sampling -> 64 точных float readback значения. Проверяет различимое wrap/clamp поведение после overwrite/copy; исходный fed-prelude fixture также проверяет свои direct/compute, lifetime, queue-order и snapshot сценарии.
- Микропроверки считают реальные входы registry_view/registry_words в guard, счётчики собраны только под cfg(test), без нового общего atomic на draw в обычном бинарнике. Нагрузки описаны выше; выборки не являются профилем игры.

### Итоговая матрица A/B

Порядок битов: VIEW_CACHE_512 / VIEW_READ_SHARED / VIEW_INTERN_L1. Каждый вариант запущен отдельным процессом; OnceLock не подменяется внутри работающего процесса.

| Флаги | descriptor:: | WARP, snapshots=0 и snapshots=1 |
| --- | --- | --- |
| 000 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 001 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 010 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 011 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 100 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 101 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 110 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |
| 111 | 124 passed, 0 failed, 7 ignored | оба прошли, по 64 точных readback |

В матрице выполнены все 16 WARP children, без пропуска из-за отсутствия enhanced barriers. В каждом реально выполнено native sampling и проверено 64 значения, суммарно 1024. Запуски используют тестовый бинарник larp_gpu-11f663dbde089e61.exe: фильтр descriptor:: и --exact host::fed_prelude_tests::warp_fed_prelude --nocapture.

### Синтетические операции

| Нагрузка | Контроль, входы в реестр | V9, входы в реестр | wall_us: контроль / V9 |
| --- | --- | --- | --- |
| 256 view × 128 обходов, один читатель | 32 768 read guards | 256 read guards | 6877 / 4734 |
| То же, шесть TLS-читателей | 196 608 read guards | 1536 read guards | 18 489 / 7806 |
| 64 view, шесть writers × 16 384 вызова | 98 304 write guards | 4974 write guards | 50 405 / 6068 |
| Cache misses, shared/exclusive guards | один одновременный читатель | шесть одновременных читателей, writer исключён | не измерялось |

Это один финальный debug-прогон с assert и тестовыми счётчиками, без статистики повторений. Ранние debug-прогоны были шумными, включая замедления одного потока; после review убран бесполезный swap(0, 0) на MRU hit в обоих новых кэшах. wall_us не используется для заявления процента прироста FPS или release-производительности. Для shared flag здесь доказана совместимость чтений и исключение writer, а не количественный выигрыш времени.

Дополнительно повторены intern-only проверки с TEST_LARP_STAGE_ISOLATED=1, LARP_OPT_VIEW_L1=0, LARP_COPY_SIMPLE_FAST_WRITE=0, LARP_OPT_VIEW_INTERN_L1=1. Cache microtest выбирает старый/новый кэш явным аргументом; реальные runtime-флаги отдельно покрыты всей восьмистрочной матрицей.

### Обязательные команды: итог на финальных исходниках

| Команда / режим | Наблюдаемый результат |
| --- | --- |
| cargo test -p larp-gpu --lib --locked --offline, все три новых флага =0 | 2787 passed, 0 failed, 85 ignored |
| Та же команда, все три новых флага =1 | 2787 passed, 0 failed, 85 ignored |
| cargo test -p larp-hle --lib --locked --offline | 710 passed, 0 failed, 6 ignored |
| cargo check -p larp --bin leek_build --locked --offline | exit 0 |
| cargo build -p larp --bin leek_build --locked --offline, dev | exit 0 |
| leek_build.exe shader-key, все три флага =0 и =1 | в обоих случаях 683148c121b73f9a, 25 904 программы |
| leek_build.exe shader-key --diff crates/larp-shader/translation --require-equal, все три флага =0 и =1 | оба exit 0, тот же ключ и число программ |

Проверены профили nvidia, amd, amd-rdna2, amd-rdna4, amd-wine. Они перечислены shader-key; это не проверка рендеринга на пяти аппаратных конфигурациях. Новый V9-набор добавляет девять unit tests к исходной базе; существующий WARP fixture расширен без отдельного увеличения числа тестов. Финальный полный GPU-прогон включает регрессию уничтоженных TLS и устранение self-swap; шесть reader threads проверены тем же финальным бинарником.

SHA256 проверенного dev leek_build.exe: 58AEC945B0224FC185AB516F848E250144E8877ECDB2F05C7AE0BF6624589AD2. Это hash исполняемого файла; translation shader-key остаётся отдельным значением 683148c121b73f9a. Контрольные логи задачи: final-v9-gpu-0/1.log, final-v9-matrix.log, final-v9-operations.log, final-v9-check.log, final-v9-build-dev.log, final-v9-key-0/1.log, final-v9-key-diff-0/1.log, final-v9-hle.log.

Сохранены существующие compiler warnings: неиспользуемый extend в mip_early и range warning в тестовом rrraw. Ошибок компиляции или тестов нет; посторонняя очистка warning-кода не выполнялась. Аппаратные NVIDIA/AMD игровые прогоны и visual/motion comparison не выполнялись: запуск игры запрещён заданием.

## Speed review и остаточные ограничения

| Рабочее изменение | Частота и граница | Render pass/GPU sync |
| --- | --- | --- |
| Новый read-cache | до двух TLS comparisons и generation load на registry lookup; один bounded allocation на впервые использующий его thread, вставка при miss | нет |
| Intern cache | полный небольшой hash и до двух comparisons на некомпактный descriptor write; bounded TLS allocation один раз/thread; глобальный write guard только при miss | нет |
| Shared reads | один reader guard на cache miss/registry scan вместо exclusive; writer всё ещё эксклюзивен | нет |
| Дополнительные pre_prep timers | три пары clocks и три counter updates на submission только при hitch detail | нет |

Число обращений по реальному кадру пока неизвестно: потолок зависит от фактического числа registry lookups/descriptor writes, а не только 6 000–16 000 draws. На miss сохраняется прежний lookup, добавляются ограниченные cache probe/insertion и hash для intern; таблицы TLS не растут с количеством кадров. Холодные промахи, writer fairness, разнообразие view и стоимость hashing требуют живого A/B. Независимый агентный review был запрошен повторно, но провайдер отклонил запуск подагентов (403); отдельного независимого заключения нет. Выполнен собственный review diff, lifetime и hot-path операций.

## Проверка в игре пользователем

Игра агентом не запускалась. Сравнить исходную v1.2.0 и кандидат на одном маршруте/сохранении/камере с одинаково тёплым кэшем, затем по одному выключать три новых флага и отдельно сравнить все =0 / все =1. Версия, settings, driver и capture mode должны совпадать. Сделать повторения и отдельные визуальные проверки; не очищать основной кэш.

Нужны real frame time p50/p95/p99/max и hitches/min, а не только средний FPS. Для длинных кадров включить LARP_LOG_HITCH_DETAIL=1 и сопоставить pre_plan/pre_views/pre_blocked/pre_sweep/pre_objects с prep phases, thin_exec_wall, thin_max_list, thin_inline, thin_other; для thin полезен существующий LARP_THIN_TRACE_MS. Если доминирует heap pass/один recording — следующий шаг per-list/ETW trace; если pre_sweep — отделить full-scan/retirement от ожидания в sweep, если pre_objects — профиль upload drain. Новые таймеры сами эти причины не устраняют.

## Инварианты рабочего дерева

Запрещённые исходники, версии, настройки shader, MIN_BATCH=64, launcher/installer и установленная копия не изменялись этой задачей. В начале уже был изменён installer/Cargo.lock. Эта пользовательская правка сохранена байт в байт и исключается из коммита. Поэтому буквальный git diff --stat по запрещённым путям в рабочем дереве показывает этот старый файл; требование пустого вывода проверяется также по самому V9-коммиту. Скрывать существующую правку через revert/stash задача не разрешала. Tags/push не выполнялись.
