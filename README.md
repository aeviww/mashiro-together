# mashiro together

## клиент яндекс музыки, для которого написан этот релей: [mashiro](https://github.com/elytrya/yandex-music-client)

сервер релей для функции «слушать вместе» десктопного клиента mashiro. позволяет слушать вместе через интернет без проброса портов и без vpn.
сервер намеренно тупой. он перекладывает байты между участниками комнаты и не делает больше ничего: не знает про яндекс музыку, временно хранит аудио комнаты, не имеет базы данных и не видит содержимого сообщений.

## чем он отличается от обычного сервера

**нет аккаунтов.** личность - это bip39 сид фраза и ключ ed25519 из неё. ни почты, ни телефона, ни пароля, ни регистрации. валидная подпись и есть пропуск.

**нет базы.** состояние комнат живёт в памяти; аудио — во временных файлах с автоочисткой.

**нет доступа к содержимому.** ключ комнаты выводится на клиенте из кода приглашения и никогда не передаётся по сети. сообщения комнаты сервер видит только как шифротекст. Временное аудио передаётся отдельно по HTTPS и доступно серверу.

**нет журнала про людей.** ни payload, ни адреса, ни ключи не пишутся никогда. остаются только счётчики.

подробности: `docs/protocol.md`, `docs/privacy.md`.

## состав репозитория

```text
crates/crypto   - сид фразы, подписи, коды приглашения, шифрование payload
crates/server   - сам релей на tokio и axum
docs            - протокол, приватность, изменения в клиенте
deploy          - systemd unit и пример nginx с wss
```

## развёртывание на vps за 5 минут

нужен любой самый дешёвый vps и домен, направленный на его адрес. для аудиокэша нужно до 512 МиБ временного места и запас памяти на две загрузки до 64 МиБ каждая.

### шаг 1. склонируйте репорзиторий

```bash
git clone https://github.com/elytrya/mashiro-together
cd mashiro-together
```

### шаг 2. поднять релей

вариант с docker:

```bash
docker compose up -d --build
curl -s http://127.0.0.1:7332/health
```

вариант без docker:

```bash
cargo build --release --bin mashiro-together-server

sudo useradd --system --no-create-home mashiro
sudo mkdir -p /opt/mashiro-together
sudo cp target/release/mashiro-together-server /opt/mashiro-together/
sudo cp config.example.toml /opt/mashiro-together/config.toml
sudo chown -R mashiro:mashiro /opt/mashiro-together

sudo cp deploy/mashiro-together.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now mashiro-together
```

### шаг 3. повесить tls

релей слушает только петлю. наружу его отдаёт nginx:

```bash
sudo cp deploy/nginx/mashiro-together.conf /etc/nginx/sites-available/
sudo sed -i 's/together.example.org/mydomain.example/g' \
  /etc/nginx/sites-available/mashiro-together.conf
sudo ln -s /etc/nginx/sites-available/mashiro-together.conf /etc/nginx/sites-enabled/
sudo certbot --nginx -d mydomain.example
sudo nginx -t && sudo systemctl reload nginx
```

с caddy всё ещё короче:

```text
together.example.org {
    reverse_proxy /ws 127.0.0.1:7332
    reverse_proxy /health 127.0.0.1:7332
}
```

### шаг 4. проверить

```bash
curl -s https://mydomain.example/health
```

ответ вроде такого:

```json
{"status":"ok","version":"0.1.0","uptime_seconds":12,"rooms_open":0,"connections_open":0}
```

### шаг 5. вписать адрес в клиент

в mashiro: «слушать вместе», вкладка «через сервер», адрес `wss://mydomain.example/ws`.

дальше кнопка «создать комнату» или «войти по коду».

## настройки

порядок приоритетов: значения по умолчанию, затем `config.toml`, затем переменные окружения.

полный список с пояснениями - в `config.example.toml` и `.env.example`.

| настройка            | переменная                                | по умолчанию |
| -------------------- | ----------------------------------------- | ------------ |
| адрес прослушивания  | `MASHIRO_TOGETHER_ADDRESS`                | `127.0.0.1`  |
| порт                 | `MASHIRO_TOGETHER_PORT`                   | `7332`       |
| участников в комнате | `MASHIRO_TOGETHER_MAX_PEERS_PER_ROOM`     | `16`         |
| сообщений в секунду  | `MASHIRO_TOGETHER_MESSAGES_PER_SECOND`    | `20`         |
| размер сообщения     | `MASHIRO_TOGETHER_MAX_MESSAGE_BYTES`      | `65536`      |
| соединений с адреса  | `MASHIRO_TOGETHER_MAX_CONNECTIONS_PER_IP` | `8`          |
| комнат с адреса      | `MASHIRO_TOGETHER_MAX_ROOMS_PER_IP`       | `4`          |
| таймаут pong         | `MASHIRO_TOGETHER_PONG_TIMEOUT_SECONDS`   | `30`         |
| льгота ведущему      | `MASHIRO_TOGETHER_HOST_GRACE_SECONDS`     | `15`         |
| пустая комната       | `MASHIRO_TOGETHER_EMPTY_ROOM_TTL_SECONDS` | `600`        |
| уровень журнала      | `MASHIRO_TOGETHER_LOG_LEVEL`              | `info`       |
| метрики              | `MASHIRO_TOGETHER_METRICS_ENABLED`        | `false`      |

путь к файлу настроек задаётся `MASHIRO_TOGETHER_CONFIG`. файла может и не быть: с одними значениями по умолчанию сервер запускается нормально.

## служебные адреса

`GET /health` - состояние, версия, аптайм, число комнат и соединений.

`GET /metrics` - prometheus, по умолчанию выключен. наружу его лучше не отдавать.

`GET /ws` - сам протокол.

## лицензия

agpl-3.0-or-later, см. `LICENSE`

## временное аудио комнаты

Когда гость не может получить поток своим аккаунтом, клиент запрашивает аудио у хоста. Хост загружает MP3 в кэш комнаты, а гость получает его отдельным HTTP-запросом. Публичные страницы не создаются. Токены выдаются через аутентифицированный WebSocket и передаются в Authorization, без параметров в URL. Загрузка доступна текущему хосту; скачивание — подключённым участникам этой комнаты.

Лимиты: 64 МиБ на трек, 8 файлов на комнату (старейший вытесняется), 512 МиБ суммарно, две операции ввода-вывода одновременно. Файлы удаляются через час или после отключения всех участников (проверка каждую секунду). Сервер поддерживает GET/HEAD и одиночные byte Range. Имена треков и токены Яндекса не передаются серверу.

Для включения обновите сервер, клиенты хоста и гостей, а также nginx из deploy/nginx/mashiro-together.conf: требуется маршрут /rooms/ и лимит тела 64m. Клиент гостя временно скачивает MP3 перед запуском; затем перемотка идёт по локальному файлу. До трёх таких файлов хранятся до выхода из комнаты или закрытия приложения. После первого обращения гостя к аудиокэшу следующий трек очереди скачивается заранее без остановки текущего. Повторные запросы используют уже загруженную копию.

Одинаковые файлы внутри комнаты определяются по SHA-256 содержимого. Перед отправкой MP3 хост проверяет наличие хеша через GET /rooms/:room/media/by-hash/:digest (доступен только текущему хосту). При совпадении возвращается ID уже имеющегося файла, без повторной передачи тела MP3. При одновременных POST сервер проверяет хеш самостоятельно и сохраняет единственную копию. Сравнение не пересекает границы комнат; срок хранения повторным запросом не продлевается.
