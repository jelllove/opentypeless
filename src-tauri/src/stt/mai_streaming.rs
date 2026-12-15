use std::time::Duration;

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::time::timeout;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, Error as WsError, Message},
    MaybeTlsStream, WebSocketStream,
};

use super::{SttConfig, SttProvider, TranscriptEvent};
use crate::error::AppError;

pub const PROVIDER: &str = "mai-streaming";
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const FINAL_TIMEOUT: Duration = Duration::from_secs(10);
const DELTA: &str = "conversation.item.input_audio_transcription.delta";
const INTERMEDIATE: &str = "conversation.item.input_audio_transcription.intermediate";
const COMPLETED: &str = "conversation.item.input_audio_transcription.completed";
type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Default)]
pub struct MaiStreamingProvider {
    socket: Option<Socket>,
    sent_audio: bool,
    stable_preview: String,
}

fn realtime_url(base: &str) -> Result<String, AppError> {
    let invalid = || {
        AppError::Config(
            "Enter the Foundry HTTPS resource root, without a path, query or credentials".into(),
        )
    };
    let mut url = url::Url::parse(base.trim()).map_err(|_| invalid())?;
    let local = cfg!(test) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (!local && url.scheme() != "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(invalid());
    }
    url.set_scheme(if local { "ws" } else { "wss" })
        .map_err(|_| invalid())?;
    url.set_path("/mai/v1/realtime");
    url.set_query(Some("intent=transcription"));
    Ok(url.into())
}

fn socket_error(error: WsError) -> AppError {
    match error {
        WsError::Http(response) => AppError::Api {
            status: response.status().as_u16(),
            body: "MAI WebSocket handshake failed".into(),
        },
        _ => AppError::Network("MAI WebSocket connection failed or was interrupted".into()),
    }
}

async fn send(socket: &mut Socket, event: Value) -> Result<(), AppError> {
    socket
        .send(Message::Text(event.to_string()))
        .await
        .map_err(socket_error)
}

fn field<'a>(event: &'a Value, key: &str) -> Result<&'a str, AppError> {
    event[key]
        .as_str()
        .ok_or_else(|| AppError::Config(format!("Invalid MAI response: missing {key}")))
}

async fn receive(socket: &mut Socket) -> Result<Value, AppError> {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                let event: Value = serde_json::from_str(&text)
                    .map_err(|_| AppError::Config("Invalid MAI response".into()))?;
                match field(&event, "type")? {
                    "error" | "conversation.item.input_audio_transcription.failed" => {
                        return Err(AppError::Config(
                            "MAI transcription failed; check the Foundry deployment, key and quota"
                                .into(),
                        ));
                    }
                    _ => return Ok(event),
                }
            }
            Some(Ok(Message::Close(_))) | None => {
                return Err(AppError::Network("MAI closed before completion".into()))
            }
            Some(Err(error)) => return Err(socket_error(error)),
            _ => continue,
        }
    }
}

async fn open(config: &SttConfig) -> Result<Socket, AppError> {
    let url = realtime_url(config.provider_endpoint.as_deref().unwrap_or_default())?;
    let deployment = config.resource_id.as_deref().unwrap_or_default().trim();
    if deployment.is_empty() || config.api_key.trim().is_empty() {
        return Err(AppError::Config(
            "MAI requires a deployment name and API key".into(),
        ));
    }
    if !matches!(config.sample_rate, 16000 | 24000) {
        return Err(AppError::Config("MAI requires 16 or 24 kHz PCM16".into()));
    }
    let mut request = url.into_client_request().map_err(socket_error)?;
    let mut key = http::HeaderValue::from_str(config.api_key.trim())
        .map_err(|_| AppError::Config("Invalid MAI API key".into()))?;
    key.set_sensitive(true);
    request.headers_mut().insert("api-key", key);
    let (mut socket, _) = connect_async(request).await.map_err(socket_error)?;
    while receive(&mut socket).await?["type"] != "session.created" {}
    send(
        &mut socket,
        json!({
            "type": "session.update",
            "session": {"type": "transcription", "audio": {"input": {
                "format": {"type": "audio/pcm", "rate": config.sample_rate},
                "transcription": {"model": deployment, "language": config.language},
                "turn_detection": null, "noise_reduction": null
            }}}
        }),
    )
    .await?;
    while receive(&mut socket).await?["type"] != "session.updated" {}
    Ok(socket)
}

// Only the suffix is shown in the capsule. The authoritative full text arrives on commit.
fn preview_tail(text: &str) -> &str {
    let start = text.char_indices().rev().nth(159).map_or(0, |(i, _)| i);
    &text[start..]
}

#[async_trait]
impl SttProvider for MaiStreamingProvider {
    fn name(&self) -> &str {
        "Microsoft MAI-Transcribe-2-Streaming"
    }

    async fn connect(&mut self, config: &SttConfig) -> Result<(), AppError> {
        *self = Self::default();
        self.socket = Some(
            timeout(SETUP_TIMEOUT, open(config))
                .await
                .map_err(|_| AppError::Timeout(SETUP_TIMEOUT))??,
        );
        Ok(())
    }

    async fn send_audio(&mut self, chunk: &[u8]) -> Result<(), AppError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let socket = self
            .socket
            .as_mut()
            .ok_or_else(|| AppError::Network("MAI not connected".into()))?;
        let event = json!({"type": "input_audio_buffer.append", "audio": STANDARD.encode(chunk)});
        timeout(FINAL_TIMEOUT, send(socket, event))
            .await
            .map_err(|_| AppError::Timeout(FINAL_TIMEOUT))??;
        self.sent_audio = true;
        Ok(())
    }

    async fn recv_transcript(&mut self) -> Result<Option<TranscriptEvent>, AppError> {
        let socket = self
            .socket
            .as_mut()
            .ok_or_else(|| AppError::Network("MAI not connected".into()))?;
        loop {
            let event = receive(socket).await?;
            let text = match field(&event, "type")? {
                DELTA => {
                    self.stable_preview.push_str(field(&event, "delta")?);
                    self.stable_preview = preview_tail(&self.stable_preview).to_owned();
                    self.stable_preview.clone()
                }
                INTERMEDIATE => {
                    let suffix = field(&event, "intermediate")?;
                    preview_tail(&format!("{}{suffix}", self.stable_preview)).to_owned()
                }
                COMPLETED => {
                    return Err(AppError::Config(
                        "Unexpected MAI completion before commit".into(),
                    ))
                }
                _ => continue,
            };
            return Ok(Some(TranscriptEvent::Partial { text }));
        }
    }

    async fn disconnect(&mut self) -> Result<Option<String>, AppError> {
        let Some(mut socket) = self.socket.take() else {
            return Ok(None);
        };
        timeout(FINAL_TIMEOUT, async {
            if !self.sent_audio {
                let _ = socket.close(None).await;
                return Ok(None);
            }
            send(&mut socket, json!({"type": "input_audio_buffer.commit"})).await?;
            loop {
                let event = receive(&mut socket).await?;
                if event["type"] == COMPLETED {
                    let text = field(&event, "transcript")?.to_owned();
                    return Ok(Some(text));
                }
            }
        })
        .await
        .map_err(|_| AppError::Timeout(FINAL_TIMEOUT))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::AppConfig;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };

    #[test]
    fn validates_resource_roots() {
        assert_eq!(
            realtime_url("https://test.services.ai.azure.com/").unwrap(),
            "wss://test.services.ai.azure.com/mai/v1/realtime?intent=transcription"
        );
        for url in [
            "",
            "http://example.org",
            "https://user@example.org",
            "https://example.org/api/projects/p",
            "https://example.org?key=secret",
            "https://example.org/#fragment",
        ] {
            assert!(realtime_url(url).is_err());
        }
    }

    #[test]
    fn switching_providers_preserves_separate_settings() {
        let mut settings: AppConfig = serde_json::from_value(json!({
            "stt_provider":"azure-speech", "stt_azure_endpoint":"https://speech.example.org"
        }))
        .unwrap();
        assert!(settings.stt_mai_live_preview);
        settings.stt_provider = PROVIDER.into();
        settings.stt_mai_endpoint = "https://mai.example.org".into();
        settings.stt_mai_deployment = "dictation".into();
        settings.stt_mai_live_preview = false;
        let mut loaded: AppConfig =
            serde_json::from_value(serde_json::to_value(settings).unwrap()).unwrap();
        assert!(!loaded.stt_mai_live_preview);
        let mai = SttConfig::from_app(&loaded, String::new(), String::new());
        assert_eq!(
            mai.provider_endpoint.as_deref(),
            Some("https://mai.example.org")
        );
        assert_eq!(mai.resource_id.as_deref(), Some("dictation"));
        loaded.stt_provider = "azure-speech".into();
        let speech = SttConfig::from_app(&loaded, String::new(), String::new());
        assert_eq!(
            speech.provider_endpoint.as_deref(),
            Some("https://speech.example.org")
        );
        assert!(speech.resource_id.is_none());
    }

    type Server = WebSocketStream<TcpStream>;

    async fn read_json(ws: &mut Server) -> Value {
        serde_json::from_str(&ws.next().await.unwrap().unwrap().into_text().unwrap()).unwrap()
    }

    async fn respond(ws: &mut Server, event: Value) {
        ws.send(Message::Text(event.to_string())).await.unwrap();
    }

    async fn session(language: Option<&str>) -> (Box<dyn SttProvider>, Server) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = SttConfig {
            provider_endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
            resource_id: Some("my-alias".into()),
            api_key: "fixture-key".into(),
            language: language.map(str::to_owned),
            ..Default::default()
        };
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            #[allow(clippy::result_large_err)]
            let handshake = |request: &Request, response: Response| {
                assert_eq!(request.headers()["api-key"], "fixture-key");
                assert_eq!(
                    request.uri().to_string(),
                    "/mai/v1/realtime?intent=transcription"
                );
                Ok(response)
            };
            let mut ws = accept_hdr_async(stream, handshake).await.unwrap();
            respond(&mut ws, json!({"type":"session.created"})).await;
            let update = read_json(&mut ws).await;
            assert_eq!(update["type"], "session.update");
            let input = &update["session"]["audio"]["input"];
            assert_eq!(input["format"], json!({"type":"audio/pcm", "rate":16000}));
            assert_eq!(
                input["transcription"],
                json!({"model":"my-alias", "language":language})
            );
            assert_eq!(input.get("turn_detection"), Some(&Value::Null));
            respond(&mut ws, json!({"type":"session.updated"})).await;
            ws
        };
        let mut provider = crate::stt::create_provider(PROVIDER, None, None).unwrap();
        let (connected, ws) = tokio::join!(provider.connect(&config), server);
        connected.unwrap();
        (provider, ws)
    }

    #[tokio::test]
    async fn streams_pcm_replaces_provisional_suffix_and_returns_one_authoritative_final() {
        let (mut provider, mut ws) = session(Some("zh")).await;
        provider.send_audio(&[1, 2, 3, 4]).await.unwrap();
        let append = read_json(&mut ws).await;
        assert_eq!(append["type"], "input_audio_buffer.append");
        assert_eq!(
            STANDARD.decode(append["audio"].as_str().unwrap()).unwrap(),
            [1, 2, 3, 4]
        );
        for (event, expected) in [
            (json!({"type":DELTA,"delta":"你好"}), "你好"),
            (json!({"type":INTERMEDIATE,"intermediate":" 云"}), "你好 云"),
            (
                json!({"type":INTERMEDIATE,"intermediate":" Azure"}),
                "你好 Azure",
            ),
            (json!({"type":DELTA,"delta":" Azure"}), "你好 Azure"),
        ] {
            respond(&mut ws, event).await;
            assert!(
                matches!(provider.recv_transcript().await.unwrap(), Some(TranscriptEvent::Partial { text }) if text == expected)
            );
        }
        let server = async {
            assert_eq!(
                read_json(&mut ws).await["type"],
                "input_audio_buffer.commit"
            );
            respond(&mut ws, json!({"type":"input_audio_buffer.committed"})).await;
            respond(&mut ws, json!({"type":DELTA,"delta":"!"})).await;
            respond(
                &mut ws,
                json!({"type":COMPLETED,"transcript":"你好 Azure!"}),
            )
            .await;
        };
        let (result, ()) = tokio::join!(provider.disconnect(), server);
        assert_eq!(result.unwrap().as_deref(), Some("你好 Azure!"));
        assert_eq!(provider.disconnect().await.unwrap(), None);
    }

    #[tokio::test]
    async fn connection_check_closes_without_audio_or_commit() {
        let (mut provider, mut ws) = session(None).await;
        assert!(provider.disconnect().await.unwrap().is_none());
        assert!(matches!(ws.next().await, Some(Ok(Message::Close(_)))));
    }

    #[tokio::test]
    async fn rejects_failed_commit_without_echoing_remote_data_or_using_a_partial() {
        let (mut provider, mut ws) = session(None).await;
        provider.send_audio(&[0; 640]).await.unwrap();
        respond(&mut ws, json!({"type":DELTA, "delta":"draft"})).await;
        provider.recv_transcript().await.unwrap();
        respond(&mut ws, json!({"type":"conversation.item.input_audio_transcription.failed", "error":"fixture-key"})).await;
        let error = provider.disconnect().await.unwrap_err();
        assert!(!error.to_string().contains("fixture-key"));
    }
}
