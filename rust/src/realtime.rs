//! Native Responses WebSockets. Authorize and settle each create separately.
use crate::{
    App,
    cluster::Permit,
    config::Platform,
    db::Ticket,
    error::*,
    protocol::{Payload, Route, credential},
    usage::Usage,
};
use axum::{
    extract::{
        ConnectInfo, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::Response,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message as Frame, client::IntoClientRequest, protocol::WebSocketConfig},
};

type Remote = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn upgrade(
    State(app): State<App>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response> {
    let auth = credential(&headers, &uri)?;
    let ip = addr.ip().to_canonical();
    app.db.authenticate(&auth, ip).await?;
    let limit = app.config.max_body_bytes;
    Ok(ws
        .max_message_size(limit)
        .max_frame_size(limit)
        .on_upgrade(move |socket| async move {
            let mut session = Session {
                app,
                ip,
                auth,
                client: socket,
                link: None,
            };
            session.run().await
        }))
}

struct Link {
    account: usize,
    remote: Remote,
    last_id: Option<String>,
}
struct Session {
    app: App,
    ip: IpAddr,
    auth: String,
    client: WebSocket,
    link: Option<Link>,
}
const CLOSED: Error = Error(StatusCode::GONE, "Client disconnected");
const NO_SLOT: Error = Error(
    StatusCode::SERVICE_UNAVAILABLE,
    "No WebSocket account available",
);

async fn send(client: &mut WebSocket, text: String) -> Result<()> {
    timeout(
        Duration::from_secs(10),
        client.send(Message::Text(text.into())),
    )
    .await
    .map_err(|_| CLOSED)?
    .map_err(|_| CLOSED)
}
async fn report(client: &mut WebSocket, err: Error) -> Result<()> {
    send(
        client,
        json!({"type":"error","status":err.0.as_u16(),"error":{"message":err.1}}).to_string(),
    )
    .await
}

async fn connect(app: &App, i: usize) -> Result<Link> {
    let a = &app.config.accounts[i];
    let secret = app.pool[i].credentials.get(a, &app.client).await?;
    let url = format!("{}/responses", a.base_url.replacen("http", "ws", 1));
    let mut request = url.into_client_request().map_err(|_| INTERNAL)?;
    let mut auth = HeaderValue::from_str(&format!(
        "Bearer {}",
        secret.to_str().map_err(|_| INTERNAL)?
    ))
    .map_err(|_| INTERNAL)?;
    auth.set_sensitive(true);
    request.headers_mut().insert(header::AUTHORIZATION, auth);
    request.headers_mut().insert(
        "openai-beta",
        HeaderValue::from_static("responses_websockets=2026-02-06"),
    );
    let options = WebSocketConfig::default()
        .max_message_size(Some(32 * 1024 * 1024))
        .max_frame_size(Some(32 * 1024 * 1024));
    let (remote, _) = timeout(
        Duration::from_secs(10),
        connect_async_with_config(request, Some(options), true),
    )
    .await
    .map_err(|_| UPSTREAM)?
    .map_err(|_| UPSTREAM)?;
    Ok(Link {
        account: i,
        remote,
        last_id: None,
    })
}

impl Session {
    async fn run(&mut self) {
        let deadline = Duration::from_secs(self.app.config.timeout_seconds);
        while let Ok(Some(Ok(msg))) = timeout(deadline, self.client.recv()).await {
            let result = match msg {
                Message::Text(text) => timeout(deadline, self.create(text.as_bytes()))
                    .await
                    .unwrap_or(Err(Error(
                        StatusCode::GATEWAY_TIMEOUT,
                        "Response timed out",
                    ))),
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => return,
                _ => Err(bad("Expected JSON text")),
            };
            if let Err(err) = result
                && (err.0 == CLOSED.0
                    || report(&mut self.client, err).await.is_err()
                    || matches!(
                        err.0,
                        StatusCode::UNAUTHORIZED
                            | StatusCode::GATEWAY_TIMEOUT
                            | StatusCode::INTERNAL_SERVER_ERROR
                    ))
            {
                return;
            }
        }
    }
    async fn create(&mut self, bytes: &[u8]) -> Result<()> {
        let route = Route::parse(&Method::POST, "/v1/responses")?;
        let payload = Payload::parse(&route, &HeaderMap::new(), bytes.to_vec().into()).await?;
        let model = payload.model(&route)?;
        let Payload::Json(mut fields) = payload else {
            return Err(bad("Expected JSON"));
        };
        if fields.get("type").and_then(Value::as_str) != Some("response.create")
            || fields.get("background").is_some_and(|v| v != false)
        {
            return Err(bad("Expected foreground response.create"));
        }
        // Never allow a shared upstream account to access another client's history.
        let previous = fields.get("previous_response_id").filter(|v| !v.is_null());
        if let Some(id) = previous
            && !id
                .as_str()
                .is_some_and(|id| Some(id) == self.link.as_ref().and_then(|l| l.last_id.as_deref()))
        {
            return Err(bad("Unknown previous_response_id"));
        }
        if ["conversation", "prompt"]
            .iter()
            .any(|k| fields.get(*k).is_some_and(|v| !v.is_null()))
        {
            return Err(bad("Stored conversations and prompts are unavailable"));
        }
        let key = self.app.db.authenticate(&self.auth, self.ip).await?;
        let group = self
            .app
            .config
            .group(key.policy.group_id)
            .ok_or(FORBIDDEN)?;
        let start = self.app.next_account().await?;
        let n = self.app.pool.len();
        let bound = self.link.as_ref().map(|link| link.account);
        let mut choices: Vec<_> = (0..n)
            .map(|offset| (start + offset) % n)
            .filter(|&i| {
                let a = &self.app.config.accounts[i];
                a.platform == Platform::Openai
                    && a.groups.contains(&group.id)
                    && a.models.contains_key(&model)
                    && (previous.is_none() || bound == Some(i))
            })
            .collect();
        if choices.is_empty() {
            return Err(FORBIDDEN);
        }
        choices.sort_by_key(|&i| (bound != Some(i), self.app.config.accounts[i].priority));
        let price = *self.app.config.prices.get(&model).ok_or(INTERNAL)?;
        let mut ticket = self
            .app
            .db
            .reserve(key, model.clone(), price, 0, group.rate_multiplier, false)
            .await?;
        let mut error = NO_SLOT;
        for i in choices {
            let Some(permit) = self.app.acquire(i).await? else {
                continue;
            };
            let a = &self.app.config.accounts[i];
            ticket.account(&a.name);
            let mut link = if bound == Some(i) {
                self.link.take().ok_or(INTERNAL)?
            } else {
                match connect(&self.app, i).await {
                    Ok(remote) => remote,
                    Err(err) => {
                        error = err;
                        continue;
                    }
                }
            };
            fields.insert("model".into(), json!(&a.models[&model]));
            let request = Value::Object(fields).to_string();
            // After send begins, never replay the request on another account.
            let keep = exchange(&mut self.client, &mut link, request, ticket, permit).await?;
            self.link = keep.then_some(link);
            return Ok(());
        }
        ticket.finish(error.0.as_u16()).await?;
        Err(error)
    }
}

async fn exchange(
    client: &mut WebSocket,
    link: &mut Link,
    request: String,
    mut ticket: Ticket,
    _permit: Permit,
) -> Result<bool> {
    let mut usage = Usage::default();
    let mut current = None;
    if link.remote.send(Frame::Text(request.into())).await.is_err() {
        ticket.finish(502).await?;
        return Err(UPSTREAM);
    }
    loop {
        tokio::select! {
            msg=client.recv()=>match msg{
                Some(Ok(Message::Ping(_)|Message::Pong(_)))=>continue,
                Some(Ok(Message::Text(text)))=>{
                    if serde_json::from_str::<Value>(&text).is_ok_and(|v|v["type"]=="response.cancel"){
                        // Closing this private upstream connection also stops any late events.
                        ticket.finish(499).await?;
                        send(client,json!({"type":"response.cancelled","response":{"id":current,"status":"cancelled"}}).to_string()).await?;
                        return Ok(false)
                    }
                    report(client,Error(StatusCode::CONFLICT,"A response is already in progress")).await?;
                }
                _=>return Err(CLOSED),
            },
            frame=link.remote.next()=>{
                let text=match frame{
                    Some(Ok(Frame::Text(text)))=>text,
                    Some(Ok(Frame::Ping(_)|Frame::Pong(_)))=>continue,
                    _=>{ticket.finish(502).await?;return Err(UPSTREAM)}
                };
                let Ok(event)=serde_json::from_str::<Value>(&text) else {
                    ticket.finish(502).await?;
                    return Err(UPSTREAM)
                };
                if let Some(id)=event.pointer("/response/id").and_then(Value::as_str){
                    current=Some(id.to_owned());
                }
                usage.observe(&event);
                match event["type"].as_str(){
                    Some("response.completed"|"response.done"|"response.incomplete")
                        if !matches!(event.pointer("/response/status").and_then(Value::as_str),Some("failed"|"cancelled"))=>{
                        ticket.observed(usage);
                        ticket.finish(200).await?;
                        link.last_id=current;
                        send(client,text.to_string()).await?;
                        return Ok(true)
                    }
                    Some("error"|"response.failed"|"response.cancelled"|"response.canceled"|"response.done"|"response.completed"|"response.incomplete")=>{
                        ticket.finish(502).await?;
                        return Err(UPSTREAM)
                    }
                    _=>send(client,text.to_string()).await?,
                }
            }
        }
    }
}
