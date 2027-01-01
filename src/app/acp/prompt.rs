use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::required_string;
use crate::{
    app::Application,
    domain::{self, Block, Event},
    model::images,
};

// Leave space for the request, its copy in the message history and other session state.
const MAX_CONTENT: usize = 8 * 1024 * 1024;

enum Piece {
    Text(String),
    Resource(String),
}

#[derive(Default)]
pub(super) struct Prompt {
    pieces: Vec<Piece>,
    images: Vec<Block>,
}

impl Application {
    pub(super) async fn execute_acp(
        &mut self,
        prompt: Prompt,
        events: mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> domain::Result<()> {
        let mut pieces = Vec::new();
        let mut attachments = Vec::new();
        for piece in prompt.pieces {
            match piece {
                Piece::Text(text) => {
                    let (text, blocks) = self.take_attachments(&text)?;
                    pieces.push(text);
                    attachments.extend(blocks);
                }
                // Resource contents are literal data, never local @file directives.
                Piece::Resource(text) => pieces.push(text),
            }
        }
        attachments.extend(prompt.images);
        self.execute_with(Some(pieces.join("\n")), attachments, Some((events, cancel)))
            .await
    }
}

enum Part<'a> {
    Text(&'a str),
    Link(&'a str),
    Image(&'a str, &'a Value),
    Resource(&'a str, &'a str),
    Blob(&'a str, &'a str, &'a Value),
}

fn part<'a>(kind: &str, item: &'a Value) -> Result<Part<'a>> {
    Ok(match kind {
        "text" => Part::Text(required_string(item, "text")?),
        "resource_link" => Part::Link(required_string(item, "uri")?),
        "image" => Part::Image(required_string(item, "data")?, item),
        "resource" => {
            let resource = &item["resource"];
            let uri = resource["uri"].as_str().unwrap_or("embedded resource");
            match (resource.get("text"), resource.get("blob")) {
                (Some(Value::String(text)), None) => Part::Resource(uri, text),
                (None, Some(Value::String(data))) => Part::Blob(uri, data, resource),
                _ => anyhow::bail!(crate::tr!("app.resource_type")),
            }
        }
        _ => anyhow::bail!(crate::tr!("app.prompt_type")),
    })
}

fn visit(params: &Value, mut accept: impl FnMut(Part<'_>) -> Result<()>) -> Result<()> {
    let content = params["prompt"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!(crate::tr!("app.prompt_array")))?;
    let mut has_content = false;
    for (index, item) in content.iter().enumerate() {
        let kind = item["type"].as_str().unwrap_or("unknown");
        let result = part(kind, item).and_then(|part| {
            has_content |= !matches!(part, Part::Text(text) if text.trim().is_empty());
            accept(part)
        });
        if let Err(error) = result {
            let uri = item
                .pointer("/resource/uri")
                .and_then(Value::as_str)
                .unwrap_or("");
            anyhow::bail!(crate::trf!("app.acp_block", index + 1));
        }
    }
    ensure!(has_content, crate::tr!("app.prompt_empty"));
    Ok(())
}

pub(super) fn validate(params: &Value) -> Result<()> {
    visit(params, |_| Ok(()))
}

pub(super) fn parse(params: &Value) -> Result<Prompt> {
    let mut prompt = Prompt::default();
    let mut remaining = images::ATTACH_MAX_FILE as usize;
    let mut size = 0;
    visit(params, |part| prompt.add(part, &mut remaining, &mut size))?;
    Ok(prompt)
}

impl Prompt {
    fn add(&mut self, part: Part<'_>, remaining: &mut usize, size: &mut usize) -> Result<()> {
        let piece = match part {
            Part::Text(text) => Some(Piece::Text(text.to_owned())),
            Part::Link(uri) => Some(Piece::Resource(format!("Resource link: {uri}"))),
            Part::Image(data, item) => {
                let bytes = decode(data, remaining)?;
                self.image(&bytes, item, size)?;
                None
            }
            Part::Resource(uri, text) => Some(Piece::Resource(format!("Resource {uri}:\n{text}"))),
            Part::Blob(uri, data, resource) => {
                let bytes = decode(data, remaining)?;
                let text = if images::sniff(&bytes).is_some() {
                    self.image(&bytes, resource, size)?;
                    format!("Resource {uri}: (image)")
                } else {
                    let text = std::str::from_utf8(&bytes)
                        .ok()
                        .filter(|s| !s.contains('\0'))
                        .ok_or_else(|| anyhow::anyhow!(crate::tr!("app.resource_format")))?;
                    format!("Resource {uri}:\n{text}")
                };
                Some(Piece::Resource(text))
            }
        };
        if let Some(piece) = piece {
            *size += match &piece {
                Piece::Text(text) | Piece::Resource(text) => text.len(),
            } + usize::from(!self.pieces.is_empty());
            self.pieces.push(piece);
        }
        ensure!(*size <= MAX_CONTENT, crate::tr!("app.content_limit"));
        Ok(())
    }

    fn image(&mut self, bytes: &[u8], item: &Value, size: &mut usize) -> Result<()> {
        let image = images::prepare_checked(bytes).map_err(|err| {
            let mime = item["mimeType"]
                .as_str()
                .unwrap_or(crate::tr!("app.undeclared"));
            anyhow::anyhow!(crate::trf!("app.image_error"))
        })?;
        *size += image.data_base64.len();
        self.images.push(image.into());
        Ok(())
    }
}

fn decode(data: &str, remaining: &mut usize) -> Result<Vec<u8>> {
    let limit = crate::tr!("app.decoded_limit");
    ensure!(data.len() <= remaining.div_ceil(3) * 4, limit);
    let bytes = STANDARD
        .decode(data)
        .map_err(|_| anyhow::anyhow!(crate::tr!("app.base64")))?;
    ensure!(bytes.len() <= *remaining, limit);
    *remaining -= bytes.len();
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_leaves_base64_decoding_to_parse() {
        for block in [
            serde_json::json!({"type":"image","data":"%%%"}),
            serde_json::json!({"type":"resource","resource":{"blob":"%%%"}}),
        ] {
            let params = serde_json::json!({"prompt":[block]});
            validate(&params).unwrap();
            assert!(parse(&params).err().unwrap().to_string().contains("base64"));
        }
    }

    #[test]
    fn decoded_budget_is_shared_and_accounts_for_padding() {
        let mut remaining = 3;
        assert_eq!(decode("YWI=", &mut remaining).unwrap(), b"ab");
        assert!(decode("YWJjZA==", &mut remaining).is_err());
        assert!(decode("YWI=", &mut remaining).is_err());
        assert_eq!(decode("YQ==", &mut remaining).unwrap(), b"a");
        assert!(decode("YQ==", &mut remaining).is_err());
    }

    #[test]
    fn resource_and_text_share_the_prepared_content_limit() {
        let params = serde_json::json!({"prompt":[
            {"type":"text", "text":"a".repeat(MAX_CONTENT - 8)},
            {"type":"resource", "resource":{"uri":"file:///note","blob":"YQ=="}}
        ]});
        let error = parse(&params).err().unwrap().to_string();
        assert!(error.contains("file:///note") && error.contains("8 MiB"));
    }
}
