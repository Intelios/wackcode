//! Only the authenticated catalogue determines membership and order. Preserve local
//! corrections by slug, separately from the latest account's advertised capabilities.

use super::*;
use crate::{Model, Reasoning, catalog};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
pub struct Config {
    pub(super) confirmed: bool,
    #[serde(skip)]
    pub status: Status,
    #[serde(skip)]
    pub email: String,
    #[serde(default)]
    limits: HashMap<String, Capabilities>,
    #[serde(default)]
    changes: HashMap<String, Capabilities>,
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
struct Capabilities {
    window: Option<u64>,
    vision: Option<bool>,
    efforts: Option<Vec<Reasoning>>,
}

pub struct Catalogue {
    pub(super) models: Vec<Model>,
    limits: HashMap<String, Capabilities>,
    pub(super) generation: String,
}

impl Config {
    pub(super) fn display(&mut self, account: Option<&Account>) {
        self.status = match account.map(Account::status).unwrap_or_default() {
            Status::Connected if !self.confirmed => Status::Confirm,
            status => status,
        };
        self.email = account.map(|a| a.email.clone()).unwrap_or_default();
    }

    pub(in crate::store) fn update(&mut self, before: &[Model], after: &[Model]) -> Result<(), String> {
        if before.len() != after.len() {
            return Err("Refresh the ChatGPT model list first.".into());
        }
        for (old, new) in before.iter().zip(after) {
            if old.id != new.id || old.name != new.name || old.max_output != new.max_output || new.format.is_some() {
                return Err("ChatGPT manages model IDs, names, format and output limits.".into());
            }
            if let Some(limit) = self.limits.get(&new.id)
                && (new.context_window.zip(limit.window).is_some_and(|(n, max)| n > max)
                    || (new.accepts_images && limit.vision == Some(false))
                    || limit
                        .efforts
                        .as_ref()
                        .is_some_and(|allowed| new.efforts.iter().any(|e| !allowed.contains(e))))
            {
                return Err(format!("These settings exceed the capabilities ChatGPT lists for {}.", new.id));
            }
            if old == new {
                continue;
            }
            let changes = self.changes.entry(old.id.clone()).or_default();
            if old.context_window != new.context_window {
                changes.window = new.context_window;
            }
            if old.efforts != new.efforts {
                changes.efforts = Some(new.efforts.clone());
            }
            if old.accepts_images != new.accepts_images {
                changes.vision = Some(new.accepts_images);
            }
        }
        Ok(())
    }

    pub(super) fn merge(&mut self, mut data: Catalogue) -> Vec<Model> {
        self.limits = data.limits;
        for model in &mut data.models {
            let Some(changes) = self.changes.get(&model.id) else {
                continue;
            };
            let limits = &self.limits[&model.id];
            if let Some(n) = changes.window {
                model.context_window = Some(n.min(limits.window.unwrap_or(n)));
            }
            if let Some(vision) = changes.vision {
                model.accepts_images = vision && limits.vision != Some(false);
            }
            if let Some(efforts) = &changes.efforts {
                model.efforts = efforts
                    .iter()
                    .copied()
                    .filter(|level| limits.efforts.as_ref().is_none_or(|allowed| allowed.contains(level)))
                    .collect();
            }
        }
        data.models
    }
}

impl AccountHandle {
    pub async fn models(self) -> Result<Catalogue, String> {
        let http = http().map_err(|e| e.message)?;
        let request = |token: &str| http.get(format!("{CHATGPT_API}/models")).bearer_auth(token).send();
        let token = self.access(None).await.map_err(|e| e.message)?;
        let mut reply = request(&token).await.map_err(|_| UNREACHABLE)?;
        if reply.status().as_u16() == 401 {
            let renewed = self.access(Some(&token)).await.map_err(|e| e.message)?;
            reply = request(&renewed).await.map_err(|_| UNREACHABLE)?;
        }
        let (status, value) = json_reply(reply).await.map_err(|e| e.message)?;
        if status != 200 {
            return Err(wack_llm::plan_error(crate::identity::app(), status, &value["error"]).message);
        }
        let catalog = catalog::load(&self.folder.join(catalog::FILE));
        parse(&value, &catalog, self.generation)
    }
}

pub(super) fn parse(body: &Value, catalog: &catalog::Catalog, generation: String) -> Result<Catalogue, String> {
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    let mut limits = HashMap::new();
    let items = body["models"].as_array().ok_or("ChatGPT returned an unexpected model list.")?;
    for item in items {
        if item["visibility"] != "list" {
            continue;
        }
        let Some(id) = item["slug"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        if !seen.insert(id) {
            continue;
        }
        let mut model = Model::new(id, None);
        model.name = item["display_name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let fill = catalog.lookup(id, CHATGPT_API).map(|s| catalog::fill(&s.listing));
        let window = item["context_window"].as_u64().filter(|n| *n > 0);
        let vision = item["input_modalities"].as_array().map(|m| m.iter().any(|v| v == "image"));
        let efforts = item["supported_reasoning_levels"].as_array().map(|levels| {
            let mut supported = levels
                .iter()
                .filter_map(|level| {
                    let name = level.as_str().or_else(|| level["effort"].as_str())?;
                    if name == "none" {
                        Some(Reasoning::Off)
                    } else {
                        Reasoning::parse(name).filter(|e| !e.is_ultra())
                    }
                })
                .collect::<Vec<_>>();
            supported.sort();
            supported.dedup();
            supported
        });
        model.context_window = window.or_else(|| fill.as_ref()?.context);
        model.max_output = item["max_output_tokens"].as_u64().or_else(|| fill.as_ref()?.output);
        model.accepts_images = vision.or_else(|| fill.as_ref()?.vision).unwrap_or(true);
        model.efforts = efforts.clone().or_else(|| fill?.efforts).unwrap_or_default();
        limits.insert(id.into(), Capabilities { window, vision, efforts });
        models.push(model);
    }
    if !items.is_empty() && models.is_empty() && items.iter().any(|v| v["visibility"] == "list") {
        return Err("ChatGPT returned an unreadable model list.".into());
    }
    Ok(Catalogue {
        models,
        limits,
        generation,
    })
}
