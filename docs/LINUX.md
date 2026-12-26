# OpenKKM на Linux

Поддерживаемые системы: **Ubuntu 22.04 / 24.04**, **Debian 11 / 12**,
**Astra Linux Special Edition 1.7 / 1.8** (x86_64, systemd).

Есть два режима работы:

- **Служба systemd** (рекомендуется для касс) — сервер работает от системного
  пользователя `openkkm`, стартует при загрузке и перезапускается при сбое.
- **Пользовательский запуск** — бинарник запускается от имени текущего пользователя,
  без прав root (переносной режим, демонстрация, разработка).

## Установка службой systemd

1. Скачайте со страницы релиза
   [github.com/matacoder/openkkm/releases](https://github.com/matacoder/openkkm/releases)
   в один каталог:
   - `openkkm-server-linux-x86_64`
   - `openkkm-linux-x86_64-packaging.tar.gz`
   - `SHA256SUMS.txt`
2. Проверьте целостность и распакуйте файлы установки:
   ```sh
   sha256sum -c SHA256SUMS.txt --ignore-missing
   tar -xzf openkkm-linux-x86_64-packaging.tar.gz
   ```
3. Установите:
   ```sh
   sudo sh install.sh ./openkkm-server-linux-x86_64
   ```
4. Откройте веб-интерфейс: <http://127.0.0.1:5893/>.

### Что делает install.sh

- проверяет, что запущен от root;
- создаёт системного пользователя `openkkm` (домашний каталог `/var/lib/openkkm`,
  оболочка `/usr/sbin/nologin`) и добавляет его в группу `dialout`;
- создаёт каталоги `/etc/openkkm` (`root:openkkm`, 0770) и `/var/lib/openkkm`
  (`openkkm:openkkm`, 0750);
- устанавливает бинарник в `/usr/local/bin/openkkm-server` (`root:root`, 0755);
- если конфигурации ещё нет — создаёт `/etc/openkkm/openkkm.toml` командой
  `openkkm-server --config /etc/openkkm/openkkm.toml init-config`, выставляет
  `data_dir = "/var/lib/openkkm"`, владельца `openkkm` и права 0600;
  содержимое существующей конфигурации не меняется, но служба должна её читать:
  файл, принадлежащий не `openkkm`, получает владельца `root:openkkm` и права 0640;
- устанавливает юнит `/etc/systemd/system/openkkm.service` и правила udev
  `/etc/udev/rules.d/99-openkkm.rules`, перечитывает правила udev;
- включает и (пере)запускает службу `openkkm` и проверяет, что она активна, не
  перезапускается после сбоя и отвечает на `/health`; иначе завершается с ошибкой;
- предупреждает, если включена замкнутая программная среда Astra Linux (см. ниже).

### Пути

| Путь | Содержимое |
|---|---|
| `/usr/local/bin/openkkm-server` | исполняемый файл |
| `/etc/openkkm/openkkm.toml` | конфигурация; права 0600 — в ней пароли доступа и ключи API |
| `/var/lib/openkkm` | журналы, WAL команд (`commands_wal.jsonl`), сертификаты TLS |
| `/etc/systemd/system/openkkm.service` | юнит systemd |
| `/etc/udev/rules.d/99-openkkm.rules` | права доступа к USB-устройствам |

### Управление

```sh
systemctl status openkkm
sudo systemctl restart openkkm
sudo systemctl stop openkkm
journalctl -u openkkm -f
```

Остановка выполняется сигналом SIGTERM и проходит корректно: сервер сразу перестаёт
принимать новые команды (они получают отказ `DeviceBusy` «сервер останавливается»),
дожидается завершения уже принятых — в том числе асинхронных и чека с оплатой картой,
ждущего ввода ПИН-кода на терминале, — и только потом закрывает порты устройств. Пока
идёт ожидание, результат можно узнать через `GetRezult`; ход ожидания пишется в журнал
каждые 10 секунд. Сервер ждёт не дольше 300 секунд: незавершённые к этому сроку команды
после запуска получат «исход неизвестен» и потребуют сверки. systemd ждёт остановки
до 330 секунд (`TimeoutStopSec=330`), и только потом завершает процесс принудительно.
Так же останавливаются служба Windows, «Выход» в трее, `POST /api/shutdown` и
перезапуск после обновления.

Юнит ограничивает права сервера: файловая система доступна только на чтение, кроме
`/var/lib/openkkm` и `/etc/openkkm` (веб-интерфейс сохраняет конфигурацию); домашние
каталоги закрыты; привилегий ядра нет. Доступ к `/dev/ttyACM*` и `/dev/ttyUSB*`
сохранён (через группу `dialout`).

## Доступ к оборудованию: группа dialout и udev

Последовательные порты (`/dev/ttyACM*`, `/dev/ttyUSB*`) по умолчанию доступны группе
`dialout`. Служба уже входит в эту группу. Правила `99-openkkm.rules` дополнительно
выдают группе `dialout` права 0660 на устройства:

| Производитель | USB VID |
|---|---|
| АТОЛ (ККТ) | `2912` |
| PAX (платёжные терминалы) | `2fb8` |

Применение правил вручную:

```sh
sudo install -m 0644 99-openkkm.rules /etc/udev/rules.d/
sudo udevadm control --reload-rules && sudo udevadm trigger
```

Для **пользовательского запуска** добавьте себя в группу и перелогиньтесь:

```sh
sudo usermod -aG dialout $USER
```

## Пользовательский запуск (без systemd)

```sh
chmod +x openkkm-server-linux-x86_64
./openkkm-server-linux-x86_64
```

Где лежат конфигурация и данные, если путь не задан явно (`--config` или
переменная `OPENKKM_CONFIG`):

- **Переносной режим** — каталог с бинарником доступен для записи: `openkkm.toml` и
  данные хранятся рядом с бинарником.
- **Каталог без прав записи** (например, бинарник в `/opt` или `/usr/local/bin`):
  конфигурация — `~/.config/openkkm/openkkm.toml`, данные — `~/.local/share/openkkm`
  (учитываются `XDG_CONFIG_HOME` и `XDG_DATA_HOME`).
- Если уже существует `/etc/openkkm/openkkm.toml` (установлена служба) или процесс
  запущен от root — используется системная конфигурация.

Автозапуск через XDG (`~/.config/autostart/openkkm.desktop`) создаётся только при
пользовательском запуске: не от root и не при установленном юните systemd.

## Обновление

**Служба systemd.** Бинарник в `/usr/local/bin` принадлежит root, и сервер под
пользователем `openkkm` не может его заменить. Веб-интерфейс сообщает о новой версии
и предлагает обновить пакетом. Обновление — скачать новую версию и снова выполнить:

```sh
sha256sum -c SHA256SUMS.txt --ignore-missing
sudo sh install.sh ./openkkm-server-linux-x86_64
```

Скрипт остановит службу, заменит бинарник и запустит её снова; конфигурация и данные
сохраняются.

**Пользовательская (переносная) установка.** Самообновление скачивает новую версию,
проверяет SHA-256 (и подпись, см. [`RELEASE.md`](RELEASE.md)), заменяет бинарник и
перезапускает процесс (`exec`).

**Под юнитом OpenKKM** (`OPENKKM_SUPERVISED=systemd`), если бинарник доступен для
записи, после установки обновления сервер завершается с кодом 75, и systemd запускает
новую версию (`RestartForceExitStatus=75`).

Чтобы OpenKKM только уведомлял о новых версиях и никогда не устанавливал их сам:

```toml
[updater]
self_install = false
```

Проверка SHA-256 обязательна всегда: без `SHA256SUMS.txt` или при несовпадении суммы
обновление не устанавливается.

### Перенос каталога данных

До v0.7.0 относительный `server.data_dir` (например, `data_dir = "data"`) отсчитывался
от каталога конфигурации: `/etc/openkkm/data` или `~/.config/openkkm/data`. Теперь для
чистых установок используется `/var/lib/openkkm/data` или `~/.local/share/openkkm/data`.

Существующий каталог **автоматически не переносится**: если в прежнем каталоге есть
данные (журнал команд `commands_wal.jsonl`, журналы, сертификаты), сервер продолжает
работать с ним и пишет в журнал «Используется прежнее расположение каталога данных».
Если данные оказались в обоих каталогах, используется тот, где журнал команд новее, а в
журнал пишется предупреждение «данные найдены в двух каталогах» — второй каталог нужно
проверить и удалить вручную.

Перенести вручную (пример для службы; для пользовательского запуска — пути из
`~/.config/openkkm` и `~/.local/share/openkkm`, без `sudo`):

```sh
sudo systemctl stop openkkm
# убедитесь, что процесс завершён: pgrep -a openkkm-server ничего не выводит
sudo mkdir -p /var/lib/openkkm
sudo mv /etc/openkkm/data /var/lib/openkkm/data
sudo chown -R openkkm:openkkm /var/lib/openkkm/data
sudo systemctl start openkkm
```

Либо укажите абсолютный путь `data_dir` в `openkkm.toml` — тогда выбор не выполняется.

## Astra Linux: замкнутая программная среда (ЗПС)

В режиме ЗПС (`DIGSIG_ELF_MODE=1` в `/etc/digsig/digsig_initramfs.conf`) ядро
запускает только ELF-файлы, подписанные доверенным ключом. Неподписанный
`openkkm-server` не запустится.

Бинарник нужно подписать ключом GPG организации до установки:

```sh
bsign -N -s --pgoptions="--default-key=<ID ключа>" ./openkkm-server-linux-x86_64
```

Открытый ключ организации должен быть добавлен в `/etc/digsig/keys/`, после чего
выполняется `sudo update-initramfs -u -k all` и перезагрузка. Порядок создания ключа и
подписи описан в официальной документации Astra Linux: раздел «Замкнутая программная
среда» на [wiki.astralinux.ru](https://wiki.astralinux.ru/).

В режиме ЗПС самоустановка обновлений отключается автоматически — OpenKKM только
уведомляет о новой версии. Каждую новую версию нужно подписать и установить через
`install.sh`.

## Минимальная версия glibc

Релизный Linux-бинарник собирается в CI через `cargo-zigbuild` с целью
`x86_64-unknown-linux-gnu.2.28`, и CI проверяет, что он не требует glibc новее 2.28.
Он работает на системах с glibc ≥ 2.28: Astra Linux SE 1.7 (glibc 2.28), Debian 10 и
новее, Ubuntu 20.04 и новее. Тесты в CI выполняются на Ubuntu 22.04 (glibc 2.35).

Проверить версию glibc: `ldd --version`.

Во время работы нужна системная библиотека `libudev1` (перечисление USB-устройств);
в Astra Linux, Debian и Ubuntu она установлена по умолчанию.

## Сборка из исходников

Для сборки на Linux нужны пакеты `libudev-dev` и `pkg-config` (крейт `serialport`
использует системную libudev):

```sh
sudo apt-get update && sudo apt-get install -y libudev-dev pkg-config
cargo build --release -p openkkm-server
```

Бинарник для старых систем (glibc 2.28), как в CI:

```sh
cargo install cargo-zigbuild --locked   # нужен также zig 0.13
cargo zigbuild --release -p openkkm-server --target x86_64-unknown-linux-gnu.2.28
```

## Диагностика

```sh
# Устройство появилось и доступно группе dialout?
ls -l /dev/ttyACM* /dev/ttyUSB*

# Пользователь службы входит в dialout?
id openkkm

# Журнал службы
journalctl -u openkkm -b --no-pager | tail -n 100

# Какой процесс занял порт веб-интерфейса
ss -ltnp | grep 5893
```

Если устройство не видно после установки правил udev — переподключите кабель.
Если служба не стартует на Astra Linux — проверьте, не включена ли ЗПС
(`grep DIGSIG_ELF_MODE /etc/digsig/digsig_initramfs.conf`) и подписан ли бинарник.
