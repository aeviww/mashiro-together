use std::env;
use std::error::Error;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use together_crypto::{encoding, identity, invite, payload, room_key};

struct Plan {
    url: String,
    rooms: usize,
    peers: usize,
    messages: usize,
}

#[derive(Default)]
struct Totals {
    connected: AtomicU64,
    sent: AtomicU64,
    received: AtomicU64,
    failed: AtomicU64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let plan = plan();
    let totals = Arc::new(Totals::default());
    let started = Instant::now();

    println!(
        "запуск: {} комнат по {} участников, {} сообщений на участника",
        plan.rooms,
        plan.peers,
        plan.messages
    );

    let mut rooms = Vec::with_capacity(plan.rooms);
    for _ in 0..plan.rooms {
        let code = invite::words();
        let url = plan.url.clone();
        let totals = Arc::clone(&totals);
        let peers = plan.peers;
        let messages = plan.messages;

        rooms.push(tokio::spawn(async move {
            room(url, code, peers, messages, totals).await;
        }));
    }

    for room in rooms {
        let _ = room.await;
    }

    let elapsed = started.elapsed();
    println!(
        "готово за {:.1} с: соединений {}, отправлено {}, принято {}, ошибок {}",
        elapsed.as_secs_f64(),
        totals.connected.load(Ordering::Relaxed),
        totals.sent.load(Ordering::Relaxed),
        totals.received.load(Ordering::Relaxed),
        totals.failed.load(Ordering::Relaxed),
    );

    Ok(())
}

fn plan() -> Plan {
    let mut args = env::args().skip(1);

    Plan {
        url: args
            .next()
            .unwrap_or_else(|| "ws://127.0.0.1:7332/ws".to_string()),
        rooms: number(args.next(), 50),
        peers: number(args.next(), 4),
        messages: number(args.next(), 20),
    }
}

fn number(value: Option<String>, fallback: usize) -> usize {
    value
        .and_then(|text| text.parse().ok())
        .filter(|parsed| *parsed > 0)
        .unwrap_or(fallback)
}

async fn room(url: String, code: String, peers: usize, messages: usize, totals: Arc<Totals>) {
    let mut workers = Vec::with_capacity(peers);

    for index in 0..peers {
        let url = url.clone();
        let code = code.clone();
        let totals = Arc::clone(&totals);

        workers.push(tokio::spawn(async move {
            if let Err(error) = peer(url, code, index == 0, messages, Arc::clone(&totals)).await {
                totals.failed.fetch_add(1, Ordering::Relaxed);
                eprintln!("участник отвалился: {error}");
            }
        }));

        
        if index == 0 {
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
    }

    for worker in workers {
        let _ = worker.await;
    }
}

async fn peer(
    url: String,
    code: String,
    creator: bool,
    messages: usize,
    totals: Arc<Totals>,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let (mut socket, _) = connect_async(url).await?;
    totals.connected.fetch_add(1, Ordering::Relaxed);

    let phrase = identity::generate_phrase(12)?;
    let key = identity::keypair_from_phrase(&phrase)?;
    let secrets = room_key::derive(&code);

    send(
        &mut socket,
        json!({"t": "auth", "pub": encoding::to_base64(key.verifying_key().as_bytes()), "v": 1}),
    )
    .await?;

    let challenge = wait(&mut socket, "challenge").await?;
    let nonce = challenge["nonce"].as_str().unwrap_or_default();
    let raw = encoding::from_base64(nonce).ok_or("nonce не читается")?;
    let signature = identity::sign_nonce(&key, &raw);

    send(
        &mut socket,
        json!({"t": "proof", "sig": encoding::to_base64(&signature.to_bytes())}),
    )
    .await?;
    wait(&mut socket, "session").await?;

    let request = if creator {
        json!({"t": "room.create", "ticket": secrets.ticket, "nick": "нагрузка"})
    } else {
        json!({"t": "room.join", "invite": secrets.ticket, "nick": "нагрузка"})
    };

    send(&mut socket, request).await?;
    wait(&mut socket, "welcome").await?;

    for index in 0..messages {
        let text = format!(r#"{{"kind":"state","positionMs":{}}}"#, index * 1000);
        let envelope = payload::seal(&secrets.key, text.as_bytes())?;

        send(&mut socket, json!({"t": "msg", "payload": {"enc": envelope}})).await?;
        totals.sent.fetch_add(1, Ordering::Relaxed);

        
        while let Ok(Some(Ok(message))) =
            timeout(Duration::from_millis(20), socket.next()).await
        {
            if matches!(message, Message::Text(_)) {
                totals.received.fetch_add(1, Ordering::Relaxed);
            }
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    socket.close(None).await?;
    Ok(())
}

async fn send<S>(socket: &mut S, message: Value) -> Result<(), Box<dyn Error + Send + Sync>>
where
    S: SinkExt<Message> + Unpin,
    <S as futures_util::Sink<Message>>::Error: Error + Send + Sync + 'static,
{
    socket.send(Message::Text(message.to_string())).await?;
    Ok(())
}

async fn wait<S>(socket: &mut S, kind: &str) -> Result<Value, Box<dyn Error + Send + Sync>>
where
    S: StreamExt<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = Duration::from_secs(15);

    loop {
        let Some(next) = timeout(deadline, socket.next()).await? else {
            return Err(format!("соединение закрылось в ожидании {kind}").into());
        };

        if let Message::Text(text) = next? {
            let value: Value = serde_json::from_str(&text)?;

            match value["t"].as_str() {
                Some(found) if found == kind => return Ok(value),
                Some("error") => return Err(format!("ошибка сервера: {value}").into()),
                _ => continue,
            }
        }
    }
}
