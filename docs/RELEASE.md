# Выпуск релиза OpenKKM

Релизы собираются и публикуются автоматически в GitHub Actions
(`.github/workflows/release.yml`). Вручную выполняется только подготовка версии и
постановка тега.

## Переход на Open-Core

[Шаблон публичного релиза](workflows/release.yml) собирает только кассовый сервер
и отключает телеметрию в задаче `verify`. Ниже описан действующий совместный выпуск.
Перед удалением `crates/openkkm-fleet` из workspace перенесите шаблон в
`.github/workflows/release.yml`, отделите сборки Fleet в `.github/workflows/ci.yml`
и синхронизируйте проверки CI и образа Docker в `packaging/linux/check-packaging.sh`.

## Чек-лист перед релизом

Требования из [`AGENTS.md`](../AGENTS.md), п. 3:

1. Обновлена версия в корневом `Cargo.toml` (`[workspace.package] version`).
2. Локально или в CI зелёные проверки:
   ```sh
   cargo clippy --workspace --all-targets -- -D warnings
   cargo test --workspace
   ```
   Те же проверки выполняет задание `verify` в `release.yml` — без них сборка релиза не начнётся.
3. Заметки к релизу написаны на русском языке.
4. Обязательные законодательные изменения (P0) выходят не позднее чем за 30 дней до
   вступления нормы в силу (см. [`docs/ROADMAP.md`](ROADMAP.md)).

## Как выпускается релиз

```sh
git tag v0.9.6
git push origin v0.9.6
```

Тег вида `vX.Y.Z` запускает `release.yml`:

| Задание | Что делает |
|---|---|
| `verify` | `cargo clippy … -D warnings` и `cargo test --workspace` на Windows и Ubuntu 22.04 |
| `windows` | `cargo build --release` сервера и сервера парка, файлы `openkkm-server-windows-x86_64.exe` и `openkkm-fleet-server-windows-x86_64.exe` |
| `linux` | проверка упаковки, `cargo zigbuild --release` сервера и сервера парка (`--target x86_64-unknown-linux-gnu.2.28`), проверка версии glibc обоих бинарников (не выше 2.28), бинарники и архив упаковки, пакеты `.deb` и `.rpm` (`scripts/build-linux-packages.sh` и `scripts/build-fleet-packages.sh`: nfpm фиксированной версии с проверкой SHA-256, `dpkg-deb`, `lintian`, `rpm -qip`) |
| `publish` | `SHA256SUMS.txt`, подпись `SHA256SUMS.txt.sig` (если задан ключ), публикация в GitHub Releases |

### Имена файлов релиза

Программа ищет файлы обновления по точным именам (`openkkm-server-*`, `SHA256SUMS.txt`,
`SHA256SUMS.txt.sig`), поэтому менять их нельзя; имена пакетов содержат версию. Файлы
сервера парка (`openkkm-fleet*`) самообновление кассы не выбирает никогда — сравнение
идёт по точному имени, а не по префиксу:

| Файл | Назначение |
|---|---|
| `openkkm-server-windows-x86_64.exe` | сервер для Windows x86_64 |
| `openkkm-server-linux-x86_64` | сервер для Linux x86_64 (glibc ≥ 2.28) |
| `openkkm-fleet-server-windows-x86_64.exe` | сервер мониторинга парка для Windows x86_64 (с v0.8.1, см. [`FLEET.md`](FLEET.md)) |
| `openkkm-fleet-server-linux-x86_64` | сервер мониторинга парка для Linux x86_64 (glibc ≥ 2.28, с v0.8.1) |
| `openkkm-linux-x86_64-packaging.tar.gz` | `install.sh`, юнит systemd, правила udev (см. [`LINUX.md`](LINUX.md)) |
| `openkkm_<версия>_amd64.deb` | пакет для Debian, Ubuntu, Astra Linux (см. «Установка пакетом» в [`LINUX.md`](LINUX.md)) |
| `openkkm-<версия>-1.x86_64.rpm` | пакет для RHEL, AlmaLinux, Rocky Linux, РЕД ОС, ALT |
| `openkkm-fleet_<версия>_amd64.deb` | сервер парка для Debian и Ubuntu |
| `openkkm-fleet-<версия>-1.x86_64.rpm` | сервер парка для систем с RPM |
| `SHA256SUMS.txt` | контрольные суммы SHA-256 всех файлов выше |
| `SHA256SUMS.txt.sig` | подпись Ed25519 файла `SHA256SUMS.txt` |

С v0.9.3 задача `linux` запускает `sh packaging/fleet/check-packaging.sh` и собирает
оба пакета сервера парка тем же nfpm с проверкой SHA-256. До публикации проверьте
состав через `dpkg-deb --contents` и `rpm -qlp`, результат `lintian --fail-on error`
и наличие обеих сумм в `SHA256SUMS.txt`. На тестовом парке проверьте установку,
`[notify.email]` через `test-notify`, ротацию токена и групповую паузу в панели
или через `/api/v1/manage`. После перезапуска проверьте, что изменения сохранились.
Команды установки и запросы приведены в [руководстве парка](FLEET.md).

### Формат SHA256SUMS.txt

Стандартный вывод `sha256sum`: одна строка на файл — 64 шестнадцатеричных символа,
два пробела, имя файла.

```text
3f2a…c9d1  openkkm-server-windows-x86_64.exe
8b7e…04aa  openkkm-server-linux-x86_64
2c91…7d3e  openkkm-fleet-server-windows-x86_64.exe
6e05…a418  openkkm-fleet-server-linux-x86_64
51c0…e7f2  openkkm-linux-x86_64-packaging.tar.gz
9d4e…1b70  openkkm_0.9.6_amd64.deb
a6f3…5c28  openkkm-0.9.6-1.x86_64.rpm
```

Проверка вручную: `sha256sum -c SHA256SUMS.txt --ignore-missing`.

### Подпись SHA256SUMS.txt.sig

Подпись Ed25519 над содержимым `SHA256SUMS.txt` целиком. В релиз кладутся сырые
64 байта (так их выдаёт `openssl pkeyutl -sign`); программа принимает также подпись в
кодировке base64.

## Проверка обновлений в программе (fail-closed)

Модуль обновления (`crates/openkkm-server/src/updater.rs`) устанавливает новую версию,
только если целостность подтверждена:

- в релизе нет `SHA256SUMS.txt` — обновление отклоняется;
- `SHA256SUMS.txt` не скачался (HTTP-ошибка, тайм-аут) — обновление отклоняется;
- в `SHA256SUMS.txt` нет строки для скачанного файла — обновление отклоняется;
- сумма SHA-256 не совпала — обновление отклоняется;
- если в программу вшит публичный ключ: нет `SHA256SUMS.txt.sig` или подпись неверна —
  обновление отклоняется.

Параметр `force` в `POST /api/update/apply` пропускает **только** проверку открытой
смены. Проверки целостности и подписи он не отключает.

Пока ключ в программу не вшит (`UPDATE_SIGNING_PUBLIC_KEY = None`), подпись не
проверяется — в журнал пишется предупреждение, а сверка SHA-256 остаётся обязательной.

## Ключ подписи обновлений

Ключ Ed25519 загружен в CI (подпись `SHA256SUMS.txt.sig` выпускается с `v0.9.3`). Начиная с `v0.9.4` публичный ключ встроен в программу (`UPDATE_SIGNING_PUBLIC_KEY = Some(...)`) — обновления без валидной подписи Ed25519 отклоняются.

### Генерация

На доверенном компьютере (лучше — без постоянного доступа в интернет):

```sh
openssl genpkey -algorithm ed25519 -out openkkm-update-signing.pem
```

Публичный ключ — сырые 32 байта в виде массива Rust:

```sh
openssl pkey -in openkkm-update-signing.pem -pubout -outform DER | tail -c 32 | xxd -i
```

Вывод вставляется в `crates/openkkm-server/src/updater.rs`:

```rust
pub const UPDATE_SIGNING_PUBLIC_KEY: Option<[u8; 32]> = Some([
    0x00, 0x00, /* … 32 байта из xxd -i … */
]);
```

и одновременно правится тест `signing_key_placeholder_is_unset` (он проверяет, что
ключ ещё не задан): его нужно заменить проверкой, что ключ задан.

### Хранение

- Приватный ключ — в секрет репозитория GitHub `UPDATE_SIGNING_KEY` (PEM целиком):
  ```sh
  gh secret set UPDATE_SIGNING_KEY < openkkm-update-signing.pem
  ```
- Офлайн-копия — на зашифрованном носителе в сейфе. На рабочих компьютерах ключ не хранится.

### Порядок включения

После вшивания ключа релизы без `SHA256SUMS.txt.sig` перестают устанавливаться. Поэтому:

1. Сначала задать секрет `UPDATE_SIGNING_KEY` и выпустить релиз — CI начнёт класть
   `SHA256SUMS.txt.sig` (в журнале задания `publish` — «SHA256SUMS.txt подписан.»).
2. Затем выпустить версию с вшитым публичным ключом. Её установят и старые версии
   (они проверяют только SHA-256), а все следующие обновления будут требовать подпись.

### Ручная подпись и проверка

```sh
# Подпись
openssl pkeyutl -sign -inkey openkkm-update-signing.pem -rawin \
  -in SHA256SUMS.txt -out SHA256SUMS.txt.sig

# Проверка
openssl pkey -in openkkm-update-signing.pem -pubout -out pub.pem
openssl pkeyutl -verify -pubin -inkey pub.pem -rawin \
  -in SHA256SUMS.txt -sigfile SHA256SUMS.txt.sig
```

Нужен OpenSSL 3.0 или новее (параметр `-rawin`).

### Ротация ключа

Программа знает только один публичный ключ, поэтому ротация проходит в два релиза:

1. Сгенерировать новый ключ. Выпустить релиз, подписанный **старым** ключом, в который
   вшит **новый** публичный ключ.
2. Заменить секрет `UPDATE_SIGNING_KEY` новым приватным ключом. Следующие релизы
   подписываются новым ключом.

Установки, пропустившие промежуточный релиз, не примут подпись новым ключом — их нужно
обновить вручную (скачать файл, проверить `sha256sum -c`, заменить бинарник или
выполнить `install.sh`). При компрометации ключа — немедленно удалить секрет, выпустить
версию с новым ключом и сообщить пользователям о ручном обновлении.
