//! A Discord gateway on localhost, for running a real shard in tests.

use serde_json::{Value, json};
use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::sleep,
};

pub const IDENTIFY: u64 = 2;
pub const RESUME: u64 = 6;

/// What the server does after an Identify or Resume.
#[derive(Clone, Copy)]
pub enum Reply {
    Nothing,
    Ready,
    ReadyThenDisconnect,
    Resumed,
    /// Ends the TCP stream without a close frame.
    Disconnect,
    Close(u16),
}

pub struct FakeServer {
    pub url: String,
    connections: Arc<Mutex<usize>>,
    requests: Arc<Mutex<Vec<u64>>>,
}

impl FakeServer {
    /// `reply` gets the opcode and how many times it has been received.
    pub async fn start(reply: fn(u64, usize) -> Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Self {
            url: format!("ws://{}", listener.local_addr().unwrap()),
            connections: Arc::default(),
            requests: Arc::default(),
        };

        let url = server.url.clone();
        let connections = Arc::clone(&server.connections);
        let requests = Arc::clone(&server.requests);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                *connections.lock().unwrap() += 1;
                let (url, requests) = (url.clone(), Arc::clone(&requests));
                // The client dropping the connection is not a failure.
                tokio::spawn(async move { serve(stream, &url, &requests, reply).await.ok() });
            }
        });
        server
    }

    pub fn connections(&self) -> usize {
        *self.connections.lock().unwrap()
    }

    /// Opcodes of every Identify and Resume, in order of arrival.
    pub fn requests(&self) -> Vec<u64> {
        self.requests.lock().unwrap().clone()
    }
}

async fn serve(
    mut stream: TcpStream,
    url: &str,
    requests: &Mutex<Vec<u64>>,
    reply: fn(u64, usize) -> Reply,
) -> io::Result<()> {
    accept_websocket(&mut stream).await?;
    // Not Discord's 45 s: the first heartbeat comes at a random time within the
    // interval, and one that is unread at a disconnect resets the connection.
    send(
        &mut stream,
        &json!({"op": 10, "d": {"heartbeat_interval": 45_000_000}}),
    )
    .await?;

    loop {
        let (frame, payload) = read_frame(&mut stream).await?;
        if frame == 8 {
            return write_frame(&mut stream, 8, &payload[..2]).await;
        }
        let message: Value = serde_json::from_slice(&payload)?;
        let op = message["op"].as_u64().unwrap();
        if op != IDENTIFY && op != RESUME {
            continue;
        }
        let count = {
            let mut requests = requests.lock().unwrap();
            requests.push(op);
            requests.iter().filter(|request| **request == op).count()
        };

        match reply(op, count) {
            Reply::Nothing => {}
            Reply::Ready => send(&mut stream, &ready(url)).await?,
            Reply::ReadyThenDisconnect => return send(&mut stream, &ready(url)).await,
            Reply::Resumed => {
                send(
                    &mut stream,
                    &json!({"op": 0, "t": "RESUMED", "s": 2, "d": {}}),
                )
                .await?;
            }
            Reply::Disconnect => {
                // The shard reconnects at once, so without a pause it would
                // use up the local ports.
                sleep(Duration::from_millis(20)).await;
                return Ok(());
            }
            Reply::Close(code) => write_frame(&mut stream, 8, &code.to_be_bytes()).await?,
        }
    }
}

fn ready(url: &str) -> Value {
    json!({"op": 0, "t": "READY", "s": 1, "d": {
        "v": 10,
        "user": {
            "id": "1", "username": "bot", "discriminator": "0", "avatar": null,
            "mfa_enabled": false, "verified": true, "email": null, "flags": 0, "bot": true,
        },
        "guilds": [],
        "session_id": "session",
        "resume_gateway_url": url,
        "shard": [0, 1],
        "application": {"id": "1", "flags": 0},
    }})
}

async fn send(stream: &mut TcpStream, message: &Value) -> io::Result<()> {
    write_frame(stream, 1, message.to_string().as_bytes()).await
}

async fn write_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = vec![0x80 | opcode];
    match u8::try_from(payload.len()) {
        Ok(len) if len < 126 => frame.push(len),
        _ => {
            frame.push(126);
            frame.extend(u16::try_from(payload.len()).unwrap().to_be_bytes());
        }
    }
    frame.extend(payload);
    stream.write_all(&frame).await
}

async fn read_frame(stream: &mut TcpStream) -> io::Result<(u8, Vec<u8>)> {
    let head = stream.read_u16().await?.to_be_bytes();
    let len = match head[1] & 0x7f {
        126 => stream.read_u16().await?,
        len => len.into(),
    };
    let mask = stream.read_u32().await?.to_be_bytes();
    let mut payload = vec![0; len.into()];
    stream.read_exact(&mut payload).await?;
    for (byte, mask) in payload.iter_mut().zip(mask.iter().cycle()) {
        *byte ^= mask;
    }
    Ok((head[0] & 0x0f, payload))
}

async fn accept_websocket(stream: &mut TcpStream) -> io::Result<()> {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(stream.read_u8().await?);
    }
    let request = String::from_utf8(request).unwrap();
    let key = request
        .lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|(_, key)| key)
        .unwrap();
    let accept = base64(&sha1(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ));
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
         Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(response.as_bytes()).await
}

// Written out because the handshake alone does not justify two dependencies.
fn sha1(input: &[u8]) -> [u8; 20] {
    let mut message = input.to_vec();
    message.push(0x80);
    message.resize((message.len() + 8).next_multiple_of(64) - 8, 0);
    message.extend((input.len() as u64 * 8).to_be_bytes());

    let mut hash: [u32; 5] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    for block in message.chunks(64) {
        let mut words: Vec<u32> = block
            .chunks(4)
            .map(|word| u32::from_be_bytes(word.try_into().unwrap()))
            .collect();
        for i in 16..80 {
            words
                .push((words[i - 3] ^ words[i - 8] ^ words[i - 14] ^ words[i - 16]).rotate_left(1));
        }
        let [mut a, mut b, mut c, mut d, mut e] = hash;
        for (i, word) in words.iter().enumerate() {
            let (f, k) = match i {
                0..20 => ((b & c) | (!b & d), 0x5a827999),
                20..40 => (b ^ c ^ d, 0x6ed9eba1),
                40..60 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6_u32),
            };
            let next = [a.rotate_left(5), f, e, k, *word]
                .into_iter()
                .fold(0, u32::wrapping_add);
            (a, b, c, d, e) = (next, a, b.rotate_left(30), c, d);
        }
        for (total, value) in hash.iter_mut().zip([a, b, c, d, e]) {
            *total = total.wrapping_add(value);
        }
    }

    let mut digest = [0; 20];
    for (bytes, word) in digest.chunks_mut(4).zip(hash) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::new();
    for chunk in input.chunks(3) {
        let bits = chunk
            .iter()
            .chain([&0, &0])
            .take(3)
            .fold(0, |bits, byte| bits << 8 | usize::from(*byte));
        for i in 0..4 {
            if i <= chunk.len() {
                output.push(ALPHABET[bits >> (18 - 6 * i) & 63].into());
            } else {
                output.push('=');
            }
        }
    }
    output
}
