use crate::fiducial::{detect_and_sample, DetectionOutput};
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    response::{Html, IntoResponse},
    routing::get,
    Router,
};
use axum_server::tls_rustls::RustlsConfig;
use futures_util::{SinkExt, StreamExt};
use image::DynamicImage;
use serde::Serialize;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::watch;

const MOBILE_HTML: &str = include_str!("web/mobile.html");

#[derive(Clone, Debug, Serialize)]
pub struct PhoneMonitorInfo {
    pub id: usize,
    pub name: String,
    pub is_ref: bool,
    pub detected: bool,
    pub rgb: Option<[u8; 3]>,
    pub sample_box: Option<[f32; 4]>,
    pub ddc_rgb: Option<[u16; 3]>,
    pub ddc_con: Option<u16>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PhoneStatus {
    pub phase: String,
    pub detected_count: usize,
    pub total_count: usize,
    pub message: String,
    pub monitors: Vec<PhoneMonitorInfo>,
    pub marker_boxes: Vec<[f32; 4]>,
}

impl Default for PhoneStatus {
    fn default() -> Self {
        Self {
            phase: "Idle".to_string(),
            detected_count: 0,
            total_count: 0,
            message: "Connected. Waiting for test patterns...".to_string(),
            monitors: Vec::new(),
            marker_boxes: Vec::new(),
        }
    }
}

pub struct IncomingFrame {
    pub image: DynamicImage,
    pub detection: DetectionOutput,
}

#[derive(Clone)]
struct ServerState {
    frame_tx: watch::Sender<Option<Arc<IncomingFrame>>>,
    status_rx: watch::Receiver<PhoneStatus>,
    connected_tx: watch::Sender<bool>,
}

pub struct ServerHandle {
    pub url: String,
    pub frame_rx: watch::Receiver<Option<Arc<IncomingFrame>>>,
    pub status_tx: watch::Sender<PhoneStatus>,
    pub connected_rx: watch::Receiver<bool>,
}

pub fn start_server(port: u16) -> anyhow::Result<ServerHandle> {
    let ip = local_ip_address::local_ip()
        .map(|i| i.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    let url = format!("https://{}:{}", ip, port);

    let (frame_tx, frame_rx) = watch::channel::<Option<Arc<IncomingFrame>>>(None);
    let (status_tx, status_rx) = watch::channel(PhoneStatus::default());
    let (connected_tx, connected_rx) = watch::channel(false);

    let subject_alt_names = vec!["localhost".to_string(), ip.clone(), "127.0.0.1".to_string()];
    let cert = rcgen::generate_simple_self_signed(subject_alt_names)?;
    let cert_pem = cert.cert.pem().into_bytes();
    let key_pem = cert.key_pair.serialize_pem().into_bytes();

    let state = Arc::new(ServerState {
        frame_tx,
        status_rx,
        connected_tx,
    });

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.block_on(async move {
            let tls_config = RustlsConfig::from_pem(cert_pem, key_pem)
                .await
                .expect("rustls config");

            let app = Router::new()
                .route("/", get(serve_mobile_html))
                .route("/ws", get(ws_handler))
                .with_state(state);

            let addr = SocketAddr::from(([0, 0, 0, 0], port));
            tracing::info!("HTTPS server listening on {}", addr);
            if let Err(e) = axum_server::bind_rustls(addr, tls_config)
                .serve(app.into_make_service())
                .await
            {
                tracing::error!("Server error: {}", e);
            }
        });
    });

    Ok(ServerHandle {
        url,
        frame_rx,
        status_tx,
        connected_rx,
    })
}

async fn serve_mobile_html() -> Html<&'static str> {
    Html(MOBILE_HTML)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<ServerState>) {
    let _ = state.connected_tx.send(true);
    let (mut sender, mut receiver) = socket.split();
    let mut status_rx = state.status_rx.clone();

    let send_task = tokio::spawn(async move {
        loop {
            if status_rx.changed().await.is_err() {
                break;
            }
            let payload = {
                let s = status_rx.borrow();
                serde_json::to_string(&*s).unwrap_or_default()
            };
            if sender.send(Message::Text(payload.into())).await.is_err() {
                break;
            }
        }
    });

    while let Some(Ok(msg)) = receiver.next().await {
        if let Message::Binary(bytes) = msg {
            let frame_tx = state.frame_tx.clone();
            // Decode & run fiducial detection off the async executor
            let res = tokio::task::spawn_blocking(move || {
                let img = image::load_from_memory(&bytes).ok()?;
                let detection = detect_and_sample(&img);
                Some(IncomingFrame { image: img, detection })
            })
            .await;

            if let Ok(Some(frame)) = res {
                let _ = frame_tx.send(Some(Arc::new(frame)));
            }
        }
    }

    send_task.abort();
    let _ = state.connected_tx.send(false);
}
