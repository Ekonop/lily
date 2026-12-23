//! Jam's relay connection: a WebSocket to `jam.visx.red` with the relay's
//! subprotocol name and the room in the path.

use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue},
};

use super::invite::RELAY_HOST;

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn connect(room: [u8; 16]) -> Result<Socket, String> {
    let mut hex = String::with_capacity(32);
    for byte in room {
        use std::fmt::Write;
        let _ = write!(hex, "{byte:02x}");
    }
    let url = format!("wss://{RELAY_HOST}/v1/room/{hex}");
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    let headers = request.headers_mut();
    headers.insert("Sec-WebSocket-Protocol", HeaderValue::from_static("lily-jam.1"));
    headers.insert("User-Agent", HeaderValue::from_static("Lily"));
    headers.insert("Accept-Language", HeaderValue::from_static("*"));
    let (socket, _) = connect_async(request).await.map_err(|e| e.to_string())?;
    Ok(socket)
}
