# Официальные стандарты, источники и регламент аудита OpenKKM

> **Принцип развития OpenKKM:** требования к продукту, протоколам и фискальным документам формируются исключительно из **официальных нормативных актов РФ**, **технических спецификаций производителей оборудования** и **обезличенной телеметрии с реальных торговых точек**. Эндпоинт `POST /Execute` поддерживается как стабильный адаптер совместимости для действующих учётных систем.

**Последний полный аудит стандартов:** `2026-12-23`  
**Следующий плановый аудит:** `1-го числа следующего месяца (09:00 МСК)` — напоминание и проверка доступности источников запускаются автоматически сервером `openkkm.ru` (Telegram + `GET /api/v1/standards-audit`), а шаблон GitHub Actions хранится в [`docs/workflows/standards-audit.yml`](workflows/standards-audit.yml).

---

## 1. Реестр официальных нормативных источников (РФ)

| Код | Источник / документ | Официальный ресурс | Ключевые требования для кассового ПО | Статус в OpenKKM (`v0.6.0`) |
|---|---|---|---|---|
| **LAW-54FZ** | Федеральный закон от 22.05.2003 № 54-ФЗ «О применении ККТ» | [nalog.gov.ru — ККТ](https://www.nalog.gov.ru/rn77/taxation/reference_work/newkkt/) · [Реестр ККТ и ФН](https://kkt-online.nalog.gov.ru/) | Обязательная фискализация, передача в ОФД, контроль 24-часовой смены, срок действия ФН, чеки коррекции | Покрыто (включая чеки коррекции ФФД 1.2 в АТОЛ и Штрих-М, алерты ОФД/ФН, WAL против дублей) |
| **FNS-662** | Приказ ФНС России от 14.09.2020 № ЕД-7-20/662@ (ФФД 1.2) | [nalog.gov.ru — Нормативные акты](https://www.nalog.gov.ru/rn77/about_fts/docs/) | Структура ФД версии ФФД 1.2: реквизиты чеков, агентские/поставщицкие теги (`1057`, `1222`, `1224`, `1226`), B2B (`1227`/`1228`), меры количества (`2108`), статусы маркировки (`2106`/`2107`) | Покрыто в АТОЛ ДТО 10 (вкл. `getRegistrationInfo`, строковый `measurementUnit`); в Штрих-М — базовый ФФД 1.2 и коррекции (маркировка КМ ФН-М → `HW-01`) |
| **FNS-236** | **Приказ ФНС России от 26.03.2025 № ЕД-7-20/236@** (вступил в силу 01.09.2025) | [nalog.gov.ru — ККТ](https://www.nalog.gov.ru/rn77/taxation/reference_work/newkkt/) | 1) **Тег `1011`** — часовая зона.<br>2) **Тег `2040`** — номер ФД чека / чека коррекции.<br>3) **Тег `1125`** — признак расчёта в «Интернет» (+ `1187`, `1008`).<br>4) **Теги безналичной оплаты `1234`–`1238` / `1082`** (карта, СБП, RRN).<br>5) **Качество печати**: шрифт ≥ 2 мм, QR ≥ 20×20 мм. | **Покрыто в `v0.6.0`** (`STD-01`, `STD-02`, `STD-05`: автоопределение `1011`, передача `2040`, проверка `1187`/`1008`, автозаполнение `1234`–`1238` из эквайринга, `scale=5` для QR ≥ 20×20 мм) |
| **FNS-1050** | **Приказ ФНС России от 08.12.2025 № ЕД-7-20/1050@** и письмо № АБ-4-20/11176@ | [nalog.gov.ru — ККТ](https://www.nalog.gov.ru/rn77/taxation/reference_work/newkkt/) | Новые ставки НДС в теге `1199`: **22% (`11`)** и **22/122 (`12`)**; УСН **5% / 7%**; единый **ФФД 1.2**; цифровой рубль (`1212 = 34`). | Ставки НДС 5/7/10/20/22% и алерты устаревшего ФФД/прошивки **покрыты в `v0.6.0`**; цифровой рубль → `PAY-02` |
| **CRPT-1944** | **ПП РФ от 21.11.2023 № 1944**, **ПП РФ № 303** и **ПП РФ № 515** — «Честный ЗНАК» | [честныйзнак.рф](https://xn--80ajghhoc2aj1c8b.xn--p1ai/) · [markirovka.ru — Разработчикам](https://markirovka.ru/) | Разрешительный режим: онлайн-проверка CDN (≤ 1,5 с), резервный **Локальный модуль ЧЗ (`localhost:5995`, Basic Auth, `/api/v1/init`, `/api/v1/cis/outCheck`)**, шлюз **ТС ПИоТ**, теги `1260`–`1265`. | **Покрыто в `v0.6.0`** (`STD-03`: 3-ступенчатый каскад CDN → ТС ПИоТ → ЛМ ЧЗ `5995`, автообнаружение ЛМ ЧЗ в Драйверах/Мастере, кнопка `/api/v1/init`, тег `1265` с `Inst`/`Ver`) |

---

## 2. Реестр официальных технических спецификаций вендоров

| Код | Производитель / система | Официальный ресурс | Протокол / API | Статус в OpenKKM (`v0.5.0`) |
|---|---|---|---|---|
| **VND-ATOL** | **АТОЛ** — Драйвер ККТ v.10 (ДТО 10) | [integration.atol.ru/api/](https://integration.atol.ru/api/) · [Центр загрузок АТОЛ (ДТО 10.x)](https://fs.atol.ru/SitePages/%D0%A6%D0%B5%D0%BD%D1%82%D1%80%20%D0%B7%D0%B0%D0%B3%D1%80%D1%83%D0%B7%D0%BA%D0%B8.aspx?raz1=%D0%9F%D1%80%D0%BE%D0%B3%D1%80%D0%B0%D0%BC%D0%BC%D0%BD%D0%BE%D0%B5%20%D0%BE%D0%B1%D0%B5%D1%81%D0%BF%D0%B5%D1%87%D0%B5%D0%BD%D0%B8%D0%B5&raz2=%D0%94%D0%A2%D0%9E&raz3=10.x) | `fptr10.dll` / `libfptr10.so` JSON API (`processJson`), `Интеграция под ФФД 1.2.pdf`, Web Requests | Проверено в бою на АТОЛ 55Ф (ДТО 10.10.9.0, ФФД 1.2); чеки коррекции и теги 236@ готовы (`v0.6.1`) |
| **VND-SHTRIH** | **Штрих-М / POScenter / Ритейл** | [github.com/shtrih-m/fr_drv_ng](https://github.com/shtrih-m/fr_drv_ng) · [Центр загрузок Штрих-М](https://www.shtrih-m.ru/support/download/) | Бинарный протокол ККТ с ФН (`ENQ/ACK/NAK/STX/LRC`), команды ФФД 1.2 (`0xFF 0x45`/`0x46`/`0x0C`/`0x39`/`0x67`–`0x69`) | Встроенный Rust-драйвер реализован в `v0.5.0`; чеки коррекции ФФД 1.2 (`v0.6.0`); полевые тесты → **`HW-01`** |
| **VND-INPAS** | **INPAS** — SmartSale / PAX S300, Q25 | [Дополнительное ПО INPAS](https://www.inpas.ru/software/dopolnitelnoe-po/) · [Облако ПО INPAS (DualConnector / PAX USB)](https://cloud.inpas.ru/index.php/s/Z466fTKq5rXYLNR) · [Карта тегов `ISAPacket` (`DualConnectorAPI/Helpers.cs`)](https://github.com/RSM-Georgia-Solutions/DualConnectorAPI/blob/master/sources/anyCPU/dcconsole/Helpers.cs) · [Коды статусов и `DCLink` (`DualConnector`)](https://github.com/papyrussolution/OpenPapyrus/blob/master/Src/PPEquip/EquipDll/BnkInpas.cpp) | Прямой бинарный протокол SmartSale SA (USB-COM / TCP, STX + len + TLV + CRC-16 `0x8005` + `ENQ/ACK/NAK/EOT`, теги `ISAPacket` 0..90, `OnSBP`) | Канальный уровень `ENQ`/`STX`/`NAK`/`EOT`, карта тегов `0..90`, статусы `1/16/17/34/53` и очистка слипа (`v0.6.1`) |
| **VND-SBER** | **Сбербанк** — UPOS / `pilot_nt` | [Торговый эквайринг СберБизнес](https://www.sberbank.ru/ru/s_m_business/bankingservice/acquiring_total) · [ЛК СберБизнес](https://sbi.sberbank.ru:9443/) · [developers.sber.ru](https://developers.sber.ru/) | Динамический C ABI `pilot_nt.dll` / `libpilot_nt.so` (`card_authorize14`, `pinpad.ini`, CP1251 слипы, СБП) | Драйвер добавлен в `v0.5.0`; полевая обкатка на реальном пинпаде → **`HW-02`** |
| **VND-ATOL-ONLINE** | **АТОЛ Онлайн** — облачная касса (сервис фискализации) | [Протокол АТОЛ Онлайн API v5 (документ 3.17 от 27.11.2026)](https://atol.online/api_v5) | HTTPS + JSON: `getToken`, `sell`/`sell_refund`/`buy`/`buy_refund`, `*_correction`, `report/<uuid>`; ФФД 1.2, НДС 22% и 22/122 | Драйвер `openkkm-driver-atol-online` (`v0.8.0`): чеки, коррекции, маркировка, идемпотентность по `external_id`; проверка на тестовом контуре → **`HW-04`** |
| **VND-NSPK** | **НСПК — Система быстрых платежей (СБП)** | [sbp.nspk.ru](https://sbp.nspk.ru/) | Стандарты QR-ссылок `https://qr.nspk.ru/...`, B2C динамический QR, требования к отображению/печати | Печать QR (`PrintSbpQr`) + флаг СБП в терминалах готовы; прямой B2C API → **`PAY-01`** |
| **VND-PERIPH** | **Периферия (Весы и GS1 DataMatrix)** | [GS1 DataMatrix Standard](https://www.gs1.org/standards/barcodes/datamatrix) · [FTDI VCP](https://ftdichip.com/drivers/vcp-drivers/) | GS1 AI (`01`, `21`, `91`, `92`, разделитель `0x1D`), COM-весы, COM-сканеры + SSE | Реализовано в `v0.5.0`; расширение списка весов по запросам точек |

---

## 2.1. Справочник вендорских протоколов и официальных точек обращения

### АТОЛ (ДТО 10 / `fptr10.dll` / JSON-задания)
АТОЛ не публикует официальные исходные коды ДТО 10 на GitHub — все официальные спецификации, схемы JSON-заданий и установщики распространяются через порталы АТОЛ:
- **Документация C API и JSON-заданий (ФФД 1.2, маркировка, коррекции, Web Requests):** [integration.atol.ru/api/](https://integration.atol.ru/api/)
- **Центр загрузок ДТО 10.x (инсталлер `KKT10-…-windows64-setup`):** [fs.atol.ru → Программное обеспечение → ДТО → 10.x](https://fs.atol.ru/SitePages/%D0%A6%D0%B5%D0%BD%D1%82%D1%80%20%D0%B7%D0%B0%D0%B3%D1%80%D1%83%D0%B7%D0%BA%D0%B8.aspx?raz1=%D0%9F%D1%80%D0%BE%D0%B3%D1%80%D0%B0%D0%BC%D0%BC%D0%BD%D0%BE%D0%B5%20%D0%BE%D0%B1%D0%B5%D1%81%D0%BF%D0%B5%D1%87%D0%B5%D0%BD%D0%B8%D0%B5&raz2=%D0%94%D0%A2%D0%9E&raz3=10.x)
- **Ключевые JSON-типы ДТО 10, используемые в OpenKKM:** `getDeviceStatus` (`deviceStatus.paperPresent`, `deviceStatus.shiftState`), `getDeviceInfo` (`deviceInfo.serial`, `configurationVersion`), `getRegistrationInfo` (`organization.vatin`, `device.registrationNumber`, `device.ffdVersion`), `getFnInfo` (`fnInfo.serial`, `validityDate`), `getShiftStatus`, `ofdExchangeStatus`, `openShift`, `closeShift`, `sell` / `sellReturn` / `buy` / `buyReturn`, `sellCorrection` / `buyCorrection`, `reportX`, `cashIn`, `cashOut`.

### INPAS SmartSale SA (DualConnector / PAX S300, Q25)
- **Официальное дополнительное ПО, USB-драйверы PAX (`PaxUSBDriver`) и дистрибутивы DualConnector 2.0:** [inpas.ru/software/dopolnitelnoe-po/](https://www.inpas.ru/software/dopolnitelnoe-po/) и прямая ссылка на [облако ПО INPAS (`cloud.inpas.ru`)](https://cloud.inpas.ru/index.php/s/Z466fTKq5rXYLNR) → `Integrirovannye kassovye resheniya` и `USB драйвера → PAX`.
- **Открытая эталонная карта полей `ISAPacket` (`0..90`) из DualConnector API:** [RSM-Georgia-Solutions/DualConnectorAPI `Helpers.cs`](https://github.com/RSM-Georgia-Solutions/DualConnectorAPI/blob/master/sources/anyCPU/dcconsole/Helpers.cs) и [`Program.cs`](https://github.com/RSM-Georgia-Solutions/DualConnectorAPI/blob/master/sources/anyCPU/dcconsole/Program.cs).
- **Открытая таблица кодов статусов и ошибок DualConnector (OpenPapyrus):** [papyrussolution/OpenPapyrus `BnkInpas.cpp`](https://github.com/papyrussolution/OpenPapyrus/blob/master/Src/PPEquip/EquipDll/BnkInpas.cpp).
- **Канальный уровень SA (COM/USB-VCP 115200 8N1 / TCP):** `[STX 0x02][len_lo][len_hi][TLV...][CRC16_lo][CRC16_hi]` (CRC-16 полином `0x8005`), управляющие байты `ENQ (0x05)`, `ACK (0x06)`, `NAK (0x15)`, `EOT (0x04)`. При получении `ENQ` во время ожидания `ACK` касса отвечает `ACK` и **не повторяет** финансовый кадр; повтор кадра выполняется только на `NAK`.
- **Ключевые коды операций (Tag 25):** `1` Оплата (`Sale`), `2` Предавторизация, `4` Отмена (`Cancel`), `26` Тест связи (`Test`), `29` Возврат (`Return`), `53` Аварийная отмена (`Emergency`), `59` Сверка итогов (`Settlement`), `63` Сервис/отчёты (`CommandMode2`: `16` повтор слипа, `20` краткий отчёт, `21` полный отчёт).
- **Ключевые теги `ISAPacket`:** `00` Amount (копейки), `04` CurrencyCode (`643`), `10` PAN (никогда не логировать!), `13` AuthorizationCode, `14` ReferenceNumber (RRN), `15` ResponseCodeHost (`00` = одобрено), `19` TextResponse (CP1251), `21` TerminalDateTime (`YYYYMMDDHHMMSS`), `23` TrxID, `25` OperationCode, `26` TerminalTrxID, `27` TerminalID, `29..32` Итоги сверки (`DebitAmount/Count`, `CreditAmount/Count`), `39` Status, `63` DeviceSerNumber, `64` CommandMode, `65` CommandMode2, `67` CommandResult, `76` CashierRequest, `77` CashierResponse, `89` ModelNo, `90` ReceiptData (очищать служебные теги `~0xDF^^...~0xDD^^/~`).
- **Официальные коды статуса (Tag 39):** `0` Неопределённый, `1` Одобрено, `16` Отказано, `17` Выполнено в OFFLINE, `34` Нет соединения, `53` Операция прервана.
- **Хост-прокси INPAS DualConnector 2.0 (`DC Service` / `DCProxy` HTTP XML):** для USB-терминалов без собственного Ethernet-выхода официальная служба `DC Service` (порт по умолчанию `SERVERPORT=9015` из `C:\Program Files (x86)\INPAS\DualConnector\Service\config\connector.xml`) принимает `POST http://127.0.0.1:9015` (`Content-Type: text/xml;charset=windows-1251`) с телом `<request><field id="00">...</field><field id="25">...</field><timeout>60</timeout><sessionID>...</sessionID></request>` и возвращает `<response><field id="39">...</field>...</response>` (или `<errorcode>`). OpenKKM обнаруживает работающий `DC Service` автоматически и переключает слот INPAS на `http://127.0.0.1:9015`.

### Локальный модуль «Честный ЗНАК» (ЛМ ЧЗ) и ТС ПИоТ
- **Официальная страница скачивания ЛМ ЧЗ (One Click Installer Windows x64 / Linux / Docker):** [честныйзнак.рф/local-module/](https://xn--80ajghhoc2aj1c8b.xn--p1ai/local-module/)
- **Пошаговая инструкция по установке и `AutoUpdateLM`:** [markirovka.ru — Локальный модуль ЧЗ](https://markirovka.ru/community/rezhim-proverok-na-kassakh/lokalnyy-modul-chestnogo-znaka)
- **Разрешительный режим и ТС ПИоТ:** [честныйзнак.рф — Кассовое ПО](https://xn--80ajghhoc2aj1c8b.xn--p1ai/business/projects/kassa/)

---

## 3. Регламент ежемесячного аудита и поиска новых источников

Чтобы OpenKKM всегда оставался актуальным без ручного «пожаротушения» за день до штрафов, действует **обязательное правило ежемесячного аудита стандартов**:

### Расписание и автоматизация
- **Когда:** **1-го числа каждого месяца в 09:00 МСК** (плюс внепланово при публикации срочных приказов ФНС или ЦРПТ).
- **Как запускается:**
  1. **Встроенный ежемесячный планировщик на `openkkm.ru` (`openkkm-telemetry-collector`)**: 1-го числа каждого месяца в 09:00 МСК проверяет HTTP-доступность всех официальных URL из раздела 1 и 2 и отправляет отчёт + чек-лист аудита в Telegram (статус также доступен по `GET /api/v1/standards-audit`).
  2. **Опционально в GitHub Actions:** готовый workflow лежит в [`docs/workflows/standards-audit.yml`](workflows/standards-audit.yml) (скопировать в `.github/workflows/standards-audit.yml` при наличии scope `workflow`) — дополнительно создаёт ежемесячный Issue по шаблону [`.github/ISSUE_TEMPLATE/standards-audit.md`](../.github/ISSUE_TEMPLATE/standards-audit.md).
  3. Ответственный разработчик (или агент по запросу «проведи ежемесячный аудит стандартов») проходит чек-лист ниже и закрывает аудит коммитом с обновлёнными `docs/STANDARDS.md`, `docs/ROADMAP.md` и `/roadmap`.

### Обязательный чек-лист аудита (6 шагов)
1. **ФНС России / 54-ФЗ / ФФД:** проверить новые приказы, письма и изменения в реестре ККТ/ФН на `nalog.gov.ru` (новые теги, ставки НДС, форматы чеков коррекции, отмена старых ФФД).
2. **ЦРПТ «Честный ЗНАК»:** проверить новые товарные группы Разрешительного режима, обновления API **Локального модуля ЧЗ (`localhost:5995`)** и реестра/требований **ТС ПИоТ** на `честныйзнак.рф` и `markirovka.ru`.
3. **Вендоры ККТ и эквайринга:** проверить свежие релизы **АТОЛ ДТО 10.x**, **Штрих-М `fr_drv_ng`**, **INPAS SmartSale**, **Сбербанк UPOS/`pilot_nt`** и изменения **НСПК СБП / Цифрового рубля**.
4. **Поиск новых источников (обязательно!):** проверить появление новых нормативных актов (Минпромторг, ЦБ РФ, Минфин, ФНС), новых обязательных протоколов маркировки/алкоголя/ветеринарии и новых массовых моделей ККТ/терминалов, которые стоит внести в реестр выше.
5. **Анализ реальной телеметрии `openkkm.ru`:** выгрузить топ-10 категорий ошибок за прошедший месяц и сопоставить их с прошивками ККТ, драйверами и требованиями стандартов.
6. **Актуализация бэклога и SLA:**
   - Зафиксировать изменения в таблице выше и в **Журнале аудитов** ниже.
   - Обязательные законодательные изменения (приоритет **P0**) должны быть поставлены в план так, чтобы релиз вышел **минимум за 30 дней** до даты вступления нормы в силу.
   - Обновить [`docs/ROADMAP.md`](ROADMAP.md) и публичную страницу [`/roadmap`](https://openkkm.ru/roadmap).

---

## 4. Журнал аудитов стандартов

| Дата | Проверил | Что выявлено и добавлено в бэклог |
|---|---|---|
| `2026-12-27` | Внеплановая проверка (`HW-04`) | Добавлен источник **VND-ATOL-ONLINE**: протокол АТОЛ Онлайн API v5, документ 3.17 от 27.11.2026 (ставки `vat22`/`vat122`, `sectoral_item_props`, `mark_code`, коды ошибок `10`–`56`). Адрес тестового контура в документе не указан — сверить при подключении. |
| `2026-12-23` | Первичный аудит (`v0.5.0`) | Зафиксированы приказы ФНС **ЕД-7-20/236@** (теги `1011`, `2040`, `1234`–`1238`, требования к шрифту/QR ≥ 20×20 мм) и **ЕД-7-20/1050@** (НДС 22%, 5/7%, ФФД 1.2), требования **ПП РФ № 1944 / № 303 / № 515** (каскад CDN → ТС ПИоТ → ЛМ ЧЗ `localhost:5995`), спецификации АТОЛ ДТО 10, Штрих-М `fr_drv_ng`, INPAS, Сбербанк `pilot_nt`, НСПК СБП. Сформирован бэклог `v0.6.0`–`v1.0.0`. |
