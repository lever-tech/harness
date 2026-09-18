use crate::{
    auth,
    cancel::Flag,
    error::{Error, Result},
    http::{Client, Exchange, Request},
    json, output,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashSet, io::Write, path::Path};

const URL: &str = "https://chatgpt.com/backend-api/codex/models?client_version=0.153.0";
#[derive(Deserialize)]
struct Raw {
    slug: String,
    display_name: String,
    visibility: String,
    priority: i32,
    #[serde(default = "modalities")]
    input_modalities: Vec<String>,
}
fn modalities() -> Vec<String> {
    vec!["text".into(), "image".into()]
}
#[derive(Deserialize)]
struct Envelope {
    models: Vec<Raw>,
}
#[derive(Serialize)]
pub struct Model {
    pub id: String,
    pub name: String,
    pub priority: i32,
}
pub struct Catalog {
    pub models: Vec<Model>,
}
impl Catalog {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > 2 * 1024 * 1024 {
            return Err(Error::new("CatalogLimit"));
        }
        let raw: Envelope = json::parse(bytes)?;
        if raw.models.len() > 256 {
            return Err(Error::new("CatalogLimit"));
        }
        let mut ids = HashSet::new();
        let mut models = Vec::new();
        for model in raw.models {
            if !crate::config::valid_text(&model.slug, 256)
                || !model
                    .slug
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_/.:".contains(&b))
                || !crate::config::valid_text(&model.display_name, 256)
                || model.display_name.chars().any(char::is_control)
                || !matches!(model.visibility.as_str(), "list" | "hide" | "none")
                || !ids.insert(model.slug.clone())
            {
                return Err(Error::new("InvalidCatalog"));
            }
            if model.visibility == "list" && model.input_modalities.iter().any(|m| m == "text") {
                models.push(Model {
                    id: model.slug,
                    name: model.display_name,
                    priority: model.priority,
                });
            }
        }
        if models.is_empty() {
            return Err(Error::new("NoAvailableModels"));
        }
        models.sort_by_key(|m| m.priority);
        Ok(Self { models })
    }
    pub fn write(&self, out: &mut dyn Write, machine: bool) -> Result<()> {
        if machine {
            return output::json(
                out,
                &json!({"version":1,"type":"models","default_model":self.models[0].id,"models":self.models}),
            );
        }
        writeln!(
            out,
            "Available Codex text models (catalog membership is not proof of entitlement):"
        )?;
        for (i, model) in self.models.iter().enumerate() {
            writeln!(out, "  {}. {} ({})", i + 1, model.name, model.id)?;
        }
        out.flush()?;
        Ok(())
    }
}
pub fn list(path: &Path, flag: &Flag) -> Result<Catalog> {
    let client = Client::new(None, false)?;
    let record = auth::credential(&client, path, flag)?;
    let headers = record.headers("application/json");
    let bytes = client.collect(
        URL,
        Request {
            method: "GET",
            headers: &headers,
            response_limit: 2 * 1024 * 1024,
            timeout_ms: 30_000,
            ..Request::default()
        },
        flag,
        &mut Exchange::default(),
    )?;
    Catalog::parse(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visible_text_models_and_stable_priority() {
        let bytes=serde_json::to_vec(&json!({"models":[{"slug":"later","display_name":"Later","visibility":"list","priority":9},{"slug":"preferred","display_name":"Preferred","visibility":"list","priority":1,"supported_in_api":false,"base_instructions":"ignore me"},{"slug":"audio","display_name":"Audio","visibility":"list","priority":0,"input_modalities":["audio"]}]})).unwrap();
        let catalog = Catalog::parse(&bytes).unwrap();
        assert_eq!(catalog.models.len(), 2);
        assert_eq!(catalog.models[0].id, "preferred");
        assert!(Catalog::parse(br#"{"models":[]}"#).is_err());
    }
}
