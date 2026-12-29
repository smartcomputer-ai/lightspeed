//! One authenticated route upgrade carries one connection to passive envd.

use std::{net::SocketAddr, time::Duration};

use axum::extract::ws::{Message as AxumMessage, WebSocket};
use environment_protocol::limits::MAX_MESSAGE_BYTES;
use futures_util::{SinkExt as _, StreamExt as _};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message as TungsteniteMessage, protocol::WebSocketConfig},
};
use tokio_util::sync::CancellationToken;

pub type GuestSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES as usize))
        .max_frame_size(Some(MAX_MESSAGE_BYTES as usize))
}

pub async fn dial_guest(address: SocketAddr) -> anyhow::Result<GuestSocket> {
    let (socket, _) =
        connect_async_with_config(format!("ws://{address}/"), Some(websocket_config()), true)
            .await?;
    Ok(socket)
}

/// Forward frames both ways until either side closes, no frame came for
/// `idle`, or `end` is cancelled: then the provider needs the guest to
/// itself, and the client has to dial again.
pub async fn proxy(
    idle: Duration,
    mut lightspeed: WebSocket,
    mut guest: GuestSocket,
    end: CancellationToken,
) {
    // Every frame on either leg resets the idle timer, including keepalives.
    loop {
        tokio::select! {
            () = end.cancelled() => break,
            message = lightspeed.recv() => {
                let Some(Ok(message)) = message else { break };
                let message = match message {
                    AxumMessage::Text(value) => TungsteniteMessage::Text(value.to_string().into()),
                    AxumMessage::Binary(value) => TungsteniteMessage::Binary(value),
                    AxumMessage::Ping(value) => TungsteniteMessage::Ping(value),
                    AxumMessage::Pong(value) => TungsteniteMessage::Pong(value),
                    AxumMessage::Close(_) => break,
                };
                if guest.send(message).await.is_err() { break }
            }
            message = guest.next() => {
                let Some(Ok(message)) = message else { break };
                let message = match message {
                    TungsteniteMessage::Text(value) => AxumMessage::Text(value.to_string().into()),
                    TungsteniteMessage::Binary(value) => AxumMessage::Binary(value),
                    TungsteniteMessage::Ping(value) => AxumMessage::Ping(value),
                    TungsteniteMessage::Pong(value) => AxumMessage::Pong(value),
                    TungsteniteMessage::Close(_) => break,
                    TungsteniteMessage::Frame(_) => continue,
                };
                if lightspeed.send(message).await.is_err() { break }
            }
            _ = tokio::time::sleep(idle) => break,
        }
    }
    // Send a close even when the opposite leg disconnected abruptly.
    let _ = guest.close(None).await;
    let _ = lightspeed.send(AxumMessage::Close(None)).await;
}

#[cfg(test)]
mod tests {
    use axum::{Router, extract::WebSocketUpgrade, routing::get};
    use tokio::{net::TcpListener, time::timeout};

    use super::*;

    async fn relay_pair(idle: Duration) -> (GuestSocket, WebSocketStream<TcpStream>) {
        relay_until(idle, CancellationToken::new()).await
    }

    async fn relay_until(
        idle: Duration,
        end: CancellationToken,
    ) -> (GuestSocket, WebSocketStream<TcpStream>) {
        let guest = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = guest.local_addr().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_address = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/",
            get(move |upgrade: WebSocketUpgrade| async move {
                let socket = dial_guest(address).await.unwrap();
                upgrade.on_upgrade(move |client| proxy(idle, client, socket, end))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let sockets = tokio::join!(async { dial_guest(relay_address).await.unwrap() }, async {
            let (stream, _) = guest.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        // The upgraded socket runs in its own task.
        server.abort();
        sockets
    }

    #[tokio::test(flavor = "current_thread")]
    async fn relay_forwards_keepalives_and_closes_envd_on_disconnect() {
        timeout(Duration::from_secs(5), async {
            let (mut client, mut envd) = relay_pair(Duration::from_secs(60)).await;
            let ping = TungsteniteMessage::Ping(vec![1].into());
            client.send(ping.clone()).await.unwrap();
            assert_eq!(envd.next().await.unwrap().unwrap(), ping);
            // A distinct payload distinguishes this from the automatic pong.
            let pong = TungsteniteMessage::Pong(vec![2].into());
            envd.send(pong.clone()).await.unwrap();
            loop {
                let frame = client.next().await.unwrap().unwrap();
                if frame == pong {
                    break;
                }
                assert_eq!(frame, TungsteniteMessage::Pong(vec![1].into()));
            }
            drop(client);
            assert!(matches!(
                envd.next().await,
                Some(Ok(TungsteniteMessage::Close(_)))
            ));
        })
        .await
        .expect("relay did not finish");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn relay_forwards_pings_and_counts_them_as_activity() {
        timeout(Duration::from_secs(5), async {
            let (mut client, mut envd) = relay_pair(Duration::from_millis(300)).await;
            // Keep the connection alive across multiple idle intervals.
            for n in 0..8 {
                let ping = TungsteniteMessage::Ping(vec![n].into());
                client.send(ping.clone()).await.unwrap();
                assert_eq!(envd.next().await.unwrap().unwrap(), ping);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let text = TungsteniteMessage::Text("after pings".into());
            client.send(text.clone()).await.unwrap();
            assert_eq!(envd.next().await.unwrap().unwrap(), text);
        })
        .await
        .expect("relay stopped while pings were flowing");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_ended_relay_closes_both_sides() {
        timeout(Duration::from_secs(5), async {
            let end = CancellationToken::new();
            let (mut client, mut envd) = relay_until(Duration::from_secs(60), end.clone()).await;
            let text = TungsteniteMessage::Text("before".into());
            client.send(text.clone()).await.unwrap();
            assert_eq!(envd.next().await.unwrap().unwrap(), text);
            end.cancel();
            for socket in [&mut client.next().await, &mut envd.next().await] {
                assert!(matches!(socket, Some(Ok(TungsteniteMessage::Close(_)))));
            }
        })
        .await
        .expect("the relay did not end");
    }
}
