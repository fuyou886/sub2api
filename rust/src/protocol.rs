use crate::{
    config::{Platform, segment},
    error::*,
};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use bytes::Bytes;
use serde::{
    Deserialize, Deserializer,
    de::{Error as _, MapAccess, Visitor},
};
use serde_json::{Map, Value, json};
use std::fmt;
use url::form_urlencoded;

pub fn query(
    uri: &Uri,
) -> impl Iterator<Item = (std::borrow::Cow<'_, str>, std::borrow::Cow<'_, str>)> {
    form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
}
pub fn credential(h: &HeaderMap, uri: &Uri) -> Result<String> {
    let mut keys = Vec::new();
    for (name, value) in query(uri) {
        match name.as_ref() {
            "key" if uri.path().starts_with("/v1beta/") => keys.push(value.into_owned()),
            "key" | "api_key" => {
                return Err(bad("Use a credential header instead of a query parameter"));
            }
            _ => {}
        }
    }
    for name in ["authorization", "x-api-key", "x-goog-api-key"] {
        for value in h.get_all(name) {
            let mut v = value.to_str().map_err(|_| AUTH)?.trim();
            if name == "authorization" {
                let (kind, secret) = v.split_once(' ').ok_or(AUTH)?;
                if !kind.eq_ignore_ascii_case("bearer") {
                    return Err(AUTH);
                }
                v = secret.trim();
            }
            keys.push(v.to_owned());
        }
    }
    let first = keys.first().ok_or(AUTH)?;
    if first.is_empty() || first.len() > 512 || keys.iter().any(|v| v != first) {
        return Err(AUTH);
    }
    Ok(keys.remove(0))
}

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Family {
    Openai,
    Messages,
    Gemini,
    Media,
    Grok,
    Video,
    Seedance,
}
pub struct Route<'a> {
    pub family: Family,
    pub path: &'a str,
    pub action: Option<(&'a str, &'a str)>,
    pub task: Option<&'a str>,
}
impl<'a> Route<'a> {
    pub fn parse(method: &Method, path: &'a str) -> Result<Self> {
        let mut path = path
            .strip_prefix("/v1/")
            .or_else(|| path.strip_prefix("/backend-api/codex/"))
            .unwrap_or_else(|| path.trim_start_matches('/'));
        if let Some(s) = path
            .strip_prefix("api/v3/")
            .or_else(|| path.strip_prefix("v3/"))
        {
            if !s.starts_with("contents/generations/tasks") {
                return Err(MISSING);
            }
            path = s;
        }
        let mut task = None;
        let mut action = None;
        use Family::*;
        let family = match (method.as_str(), path) {
            (
                "POST",
                "chat/completions"
                | "responses"
                | "responses/compact"
                | "responses/input_tokens"
                | "embeddings"
                | "alpha/search",
            ) => Openai,
            ("POST", "messages" | "messages/count_tokens") => Messages,
            ("POST", "images/generations" | "images/edits") => Media,
            ("POST", "tts" | "stt" | "web_search" | "x_search") => Grok,
            ("POST", "videos" | "videos/generations" | "videos/edits" | "videos/extensions") => {
                Video
            }
            ("POST", "contents/generations/tasks") => Seedance,
            ("POST", s) if s.starts_with("v1beta/models/") => {
                let (model, verb) = s["v1beta/models/".len()..].split_once(':').ok_or(MISSING)?;
                if !segment(model)
                    || !matches!(
                        verb,
                        "generateContent"
                            | "streamGenerateContent"
                            | "countTokens"
                            | "embedContent"
                            | "predict"
                    )
                {
                    return Err(MISSING);
                }
                action = Some((model, verb));
                Gemini
            }
            ("GET" | "DELETE", s) if s.starts_with("contents/generations/tasks/") => {
                let id = &s["contents/generations/tasks/".len()..];
                if !segment(id) {
                    return Err(MISSING);
                }
                task = Some(id);
                Seedance
            }
            ("GET", s) if s.starts_with("videos/") => {
                let parts: Vec<_> = s.split('/').collect();
                let id = match parts.as_slice() {
                    [_, "generations" | "edits" | "extensions", id]
                    | [_, "generations" | "edits" | "extensions", id, "content"] => id,
                    [_, id] | [_, id, "content"] => id,
                    _ => return Err(MISSING),
                };
                if !segment(id) {
                    return Err(MISSING);
                }
                task = Some(*id);
                Video
            }
            _ => return Err(MISSING),
        };
        Ok(Self {
            family,
            path,
            task,
            action,
        })
    }
    pub fn accepts(&self, platform: Platform) -> bool {
        use Family::*;
        match self.family {
            Openai | Media => matches!(platform, Platform::Openai | Platform::Grok),
            Messages => platform == Platform::Anthropic,
            Gemini => platform == Platform::Gemini,
            Grok | Video => platform == Platform::Grok,
            Seedance => platform == Platform::Seedance,
        }
    }
    pub fn media(&self) -> bool {
        matches!(
            self.family,
            Family::Media | Family::Video | Family::Seedance
        )
    }
    pub fn task_kind(&self) -> Option<&'static str> {
        match self.family {
            Family::Video => Some("grok"),
            Family::Seedance => Some("seedance"),
            _ => None,
        }
    }
    pub fn target(&self, model: &str) -> String {
        if let Some((_, action)) = self.action {
            return format!("models/{model}:{action}");
        }
        if self.family == Family::Video
            && let Some(id) = self.task
        {
            let suffix = if self.path.ends_with("/content") {
                "/content"
            } else {
                ""
            };
            return format!("videos/{id}{suffix}");
        }
        if self.path == "videos" {
            return "videos/generations".to_string();
        }
        self.path.to_owned()
    }
}

// Decode the top-level object once. Never bill one duplicate field and forward another.
struct Object(Map<String, Value>);
impl<'de> Deserialize<'de> for Object {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct Fields;
        impl<'de> Visitor<'de> for Fields {
            type Value = Object;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("JSON object")
            }
            fn visit_map<M: MapAccess<'de>>(
                self,
                mut map: M,
            ) -> std::result::Result<Object, M::Error> {
                let mut fields = Map::new();
                while let Some((k, v)) = map.next_entry::<String, Value>()? {
                    if let Some(old) = fields.insert(k, v.clone())
                        && old != v
                    {
                        return Err(M::Error::custom("conflicting fields"));
                    }
                }
                Ok(Object(fields))
            }
        }
        d.deserialize_map(Fields)
    }
}
pub enum Payload {
    Json(Map<String, Value>),
    Form(Vec<Part>),
    Empty,
}
pub struct Part {
    name: String,
    filename: Option<String>,
    mime: Option<String>,
    data: Bytes,
}
impl Payload {
    pub async fn parse(route: &Route<'_>, headers: &HeaderMap, body: Bytes) -> Result<Self> {
        if route.task.is_some() {
            return Ok(Self::Empty);
        }
        let ty = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json");
        if ty.starts_with("multipart/form-data") && matches!(route.path, "images/edits" | "stt") {
            let invalid = bad("Invalid multipart form");
            let boundary = multer::parse_boundary(ty).map_err(|_| invalid)?;
            let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(body) });
            let mut input = multer::Multipart::new(stream, boundary);
            let mut fields = vec![];
            let mut model_seen = false;
            while let Some(f) = input.next_field().await.map_err(|_| invalid)? {
                let name = f.name().ok_or(invalid)?.to_owned();
                if fields.len() >= 128 || name.is_empty() || name.chars().any(char::is_control) {
                    return Err(invalid);
                }
                if name == "model" {
                    if model_seen || f.file_name().is_some() {
                        return Err(invalid);
                    }
                    model_seen = true;
                }
                let filename = f.file_name().map(str::to_owned);
                let mime = f.content_type().map(ToString::to_string);
                let data = f.bytes().await.map_err(|_| invalid)?;
                fields.push(Part {
                    name,
                    filename,
                    mime,
                    data,
                });
            }
            return Ok(Self::Form(fields));
        }
        if !ty
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
        {
            return Err(Error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected JSON"));
        }
        let Object(fields) =
            serde_json::from_slice(&body).map_err(|_| bad("Invalid JSON or conflicting fields"))?;
        Ok(Self::Json(fields))
    }
    pub fn model(&self, route: &Route<'_>) -> Result<String> {
        let id = match self {
            Self::Json(m) => {
                if let Some((model, _)) = route.action {
                    if m.contains_key("model") {
                        return Err(bad("Use the model in the request path"));
                    }
                    Some(model)
                } else {
                    m.get("model").and_then(Value::as_str)
                }
            }
            Self::Form(parts) => parts
                .iter()
                .find(|p| p.name == "model")
                .and_then(|p| std::str::from_utf8(&p.data).ok()),
            _ => None,
        };
        id.filter(|m| segment(m))
            .map(str::to_owned)
            .ok_or(bad("Invalid or missing model"))
    }
    pub fn duration(&self) -> Result<u32> {
        if let Self::Json(m) = self
            && let Some(d) = m.get("duration")
        {
            return d
                .as_u64()
                .filter(|v| (1..=15).contains(v))
                .map(|v| v as u32)
                .ok_or(bad("Expected duration from 1 to 15"));
        }
        Ok(8)
    }
    pub fn attach(
        &mut self,
        route: &Route<'_>,
        builder: reqwest::RequestBuilder,
        target: &str,
    ) -> Result<reqwest::RequestBuilder> {
        match self {
            Self::Json(m) => {
                if route.action.is_none() {
                    m.insert("model".into(), json!(target));
                }
                if route.path == "chat/completions" && m.get("stream") == Some(&Value::Bool(true)) {
                    let opts = m.entry("stream_options").or_insert_with(|| json!({}));
                    opts.as_object_mut()
                        .ok_or(bad("Invalid stream_options"))?
                        .insert("include_usage".into(), json!(true));
                }
                Ok(builder.json(m))
            }
            Self::Form(parts) => {
                use reqwest::multipart::{Form, Part};
                let mut form = Form::new();
                for p in parts {
                    if p.name == "model" {
                        form = form.text("model", target.to_owned());
                        continue;
                    }
                    let mut part = Part::stream(p.data.clone());
                    if let Some(name) = &p.filename {
                        part = part.file_name(name.clone());
                    }
                    if let Some(mime) = &p.mime {
                        part = part.mime_str(mime).map_err(|_| bad("Invalid file type"))?;
                    }
                    form = form.part(p.name.clone(), part);
                }
                Ok(builder.multipart(form))
            }
            Self::Empty => Ok(builder),
        }
    }
}
