//! Settings: one section at a time on the stage, its navigation in the sidebar's pane.
//!
//! The navigation groups the sections (Look, Models, Agent, Reach); without the sidebar the same
//! groups head the page as tracks of pills, wrapping onto more lines in a narrow window. Each page
//! is a head and cards of rows, built from `settings_kit.rs`.
//!
//! Settings › Providers follows version 2: an overview of the connections to model APIs,
//! each with an on / off switch (off keeps the key and models, out of the model menu), and a page
//! per connection that edits its address, its key and its models. A new connection opens the same
//! page, and a bar at the foot saves or discards what changed. A model is its id, its context
//! window and max output if known, a Vision switch, and, as in version 2, a Reasoning switch with
//! the efforts its endpoint accepts (the chat's effort menu offers only those). A new model does
//! not reason; switching Reasoning on starts it at Off, Low, Medium and High, version 2's default.
//!
//! ChatGPT uses a separate sign-in card. Its provider fixes the address and model list.
//! Users can edit the connection name and model capabilities within the advertised limits.
//!
//! The model catalogue fills those (`model_catalog.rs`, `wack_core::catalog`): typing in an id
//! field offers the catalogue's models under it, and picking one fills the row, which stays
//! editable. Fetch models lists what the connection's own address offers.
//!
//! A key is typed into a masked field, handed to the store once, and the field is cleared: it is
//! never drawn, copied or kept anywhere else (docs/security.md). Editing a connection with a saved
//! key leaves the field empty: blank keeps the key, and the form never asks the store for it until
//! the user asks to see it with the eye beside the field. The eye shows the saved key in place,
//! plainly; until it is edited it is still the saved key, so saving keeps it rather than replacing
//! it, and hiding it puts the field back to empty bullets. A key typed into the field can be
//! looked at the same way. Leaving Settings puts the field away again.
//! Adding or saving a connection sends nothing over the network. Only Fetch models (to the address
//! in the editor) and the catalogue's Refresh (to models.dev) do, and only when pressed.
//!
//! The form's fields live in [`ProviderForm`], owned by the app state, so leaving Settings
//! half-way keeps what was typed. The page itself draws from plain data and dispatches actions.

use std::{collections::HashSet, f32::consts::PI};

use gpui::{AnyElement, App, AppContext, Entity, EntityId, Pixels, ScrollHandle, SharedString, Transformation, div, prelude::*, px, radians};
use wack_core::{
    Connection, DEFAULT_EFFORTS, Model, NewConnection, Reasoning, WireFormat,
    catalog::{self, Match, Suggestion},
};

use crate::{
    actions::{
        CancelChatGpt, ChatGptUsage, ConnectChatGpt, EnableChatGpt, ReconnectChatGpt, RefreshChatGpt, SignOutChatGpt,
        AddModelRow, ChooseFormat, ClickVersionFooter, CloseConnectionForm, CloseSettings, DiscardConnection, EditConnection, OpenConnectionForm,
        OpenSettingsSection, RemoveConnection, RemoveModelRow, SaveConnection, SetModelFormat, SwitchConnection, ToggleAutoRetry,
        ToggleConnectionKey, ToggleModelEffort, ToggleModelReasoning, ToggleModelRow, ToggleModelVision,
    },
    appearance_page::{self, AppearanceData},
    actions::FetchModels as FetchModelsAction,
    model_catalog::{CatalogLine, FETCH_SHOWN, FetchView, SuggestRow, SuggestView, catalog_card, fetch_picker, filled_note, suggest_card},
    button::{Button, Kind},
    icon::Icon,
    settings_kit::{PAGE_WIDTH, card, dispatch, pill, segmented, staged_head},
    tags::Tag,
    text_field::TextField,
    theme::Theme,
    tools_page::switch,
    typography::{Type, Typography},
};

/// One model in the editor: its fields, and what reasoning its endpoint accepts.
#[derive(Clone)]
pub struct ModelField {
    pub id: Entity<TextField>,
    /// What the app calls the model ("GLM 5.3"); blank shows the id.
    pub name: Entity<TextField>,
    pub context: Entity<TextField>,
    /// The most it writes in one reply; optional, a ceiling on what requests ask for.
    pub output: Entity<TextField>,
    /// The Reasoning switch. Off saves no efforts: the model does not reason.
    pub reasoning: bool,
    /// The efforts ticked while Reasoning is on, low to high.
    pub efforts: Vec<Reasoning>,
    /// The Vision switch: whether the model is sent pictures. A new row accepts.
    pub accepts_images: bool,
    /// Optional per-model wire-format override (`None` inherits the connection's format).
    pub format: Option<WireFormat>,
    /// The row is open to its fields, as version 2's were. A new row opens; a saved model's
    /// row starts folded to one line.
    pub open: bool,
    /// The model as last read, for the folded line.
    pub summary: Option<ModelSummary>,
    /// Where the row's facts came from, while its id is still the one they were filled for.
    pub filled: Option<Filled>,
}

/// A row the model catalogue filled.
#[derive(Clone, Debug, PartialEq)]
pub struct Filled {
    /// The id the facts belong to: the note goes once the id is changed.
    pub id: String,
    /// "OpenRouter", or the maker's record.
    pub source: SharedString,
    /// Something to check, such as efforts nobody listed.
    pub note: Option<&'static str>,
}

/// The catalogue's suggestions under one model id field, while there are any.
#[derive(Clone)]
pub struct ModelSuggest {
    /// The id field they hang under.
    pub field: EntityId,
    pub query: String,
    pub matches: Vec<Suggestion>,
    pub selected: usize,
}

/// Fetch models: the provider's own list of models, once asked for.
#[derive(Clone, Default)]
pub enum Fetch {
    #[default]
    Idle,
    Loading { host: SharedString },
    Failed(SharedString),
    Listed(FetchList),
}

#[derive(Clone)]
pub struct FetchList {
    pub host: SharedString,
    pub models: Vec<Fetched>,
    /// Narrows a long list.
    pub filter: Entity<TextField>,
    pub scroll: ScrollHandle,
}

/// One model a provider listed.
#[derive(Clone, Debug, PartialEq)]
pub struct Fetched {
    pub id: String,
    pub ticked: bool,
    /// The connection already has it.
    pub present: bool,
    /// What the catalogue knows, if anything: "1M · 128k out · low–max · vision".
    pub facts: Option<SharedString>,
}

/// A catalogue listing's facts in a few words, for a suggestion or a fetched model.
pub fn listing_facts(listing: &catalog::Listing) -> SharedString {
    let mut facts = Vec::new();
    if let Some(context) = listing.context {
        facts.push(tokens_about(context));
    }
    if let Some(output) = listing.output {
        facts.push(format!("{} out", tokens_about(output)));
    }
    match (listing.reasons, listing.efforts.as_deref()) {
        (_, Some([first, .., last])) => facts.push(format!("{}–{}", level_word(*first), level_word(*last))),
        (_, Some([only])) => facts.push(level_word(*only).to_string()),
        (Some(true), _) => facts.push("reasoning".to_string()),
        _ => {}
    }
    if listing.vision == Some(true) {
        facts.push("vision".to_string());
    }
    facts.join(" · ").into()
}

fn level_word(level: catalog::Level) -> &'static str {
    match level {
        catalog::Level::Off => "off",
        catalog::Level::Minimal => "minimal",
        catalog::Level::Low => "low",
        catalog::Level::Medium => "medium",
        catalog::Level::High => "high",
        catalog::Level::Xhigh => "xhigh",
        catalog::Level::Max => "max",
    }
}

/// A model row's folded line: its id, and its context and max output rounded for reading.
#[derive(Clone, Default)]
pub struct ModelSummary {
    pub id: SharedString,
    pub name: SharedString,
    pub context: SharedString,
    pub output: SharedString,
}

/// A list of efforts as saved: sorted, and empty when it reasons at nothing above Off.
fn saved_efforts(efforts: &[Reasoning]) -> Vec<Reasoning> {
    let mut efforts: Vec<Reasoning> = efforts.iter().copied().filter(|effort| !effort.is_ultra()).collect();
    efforts.sort();
    efforts.dedup();
    if efforts.iter().all(|effort| *effort == Reasoning::Off) { Vec::new() } else { efforts }
}

/// The new or edited connection, kept while the user looks elsewhere.
pub struct ProviderForm {
    pub waiting: bool,
    pub refreshing_plan: bool,
    /// The saved connection being edited; `None` while adding one.
    pub editing: Option<String>,
    pub name: Entity<TextField>,
    pub address: Entity<TextField>,
    pub key: Entity<TextField>,
    /// The saved key the field is showing for a look. While it is what the field holds, the key
    /// is unchanged: saving sends none, and the form is not dirty.
    revealed_key: Option<String>,
    pub format: WireFormat,
    pub models: Vec<ModelField>,
    pub error: Option<SharedString>,
    pub notice: Option<SharedString>,
    /// Tells a save's notice from a later one, so the first one's timer cannot hide it.
    pub notice_serial: u64,
    /// The connection editor is on the page.
    pub open: bool,
    /// The catalogue's suggestions under the model id field being typed in.
    pub suggest: Option<ModelSuggest>,
    /// The field and text ⎋ or a pick closed the suggestions for: shut until either changes.
    pub suggest_hold: Option<(EntityId, String)>,
    pub fetch: Fetch,
    /// Tells a Fetch's answer from a later one's.
    pub fetch_serial: u64,
}

impl ProviderForm {
    pub fn new(cx: &mut App) -> Self {
        Self {
            waiting: false,
            refreshing_plan: false,
            editing: None,
            name: cx.new(|cx| TextField::new(Type::Ui, "Work, Local, OpenRouter…", cx)),
            address: cx.new(|cx| TextField::new(Type::Ui, format_placeholder(WireFormat::OpenaiChat), cx)),
            key: cx.new(|cx| TextField::new(Type::Ui, "Paste the key", cx).masked()),
            revealed_key: None,
            format: WireFormat::OpenaiChat,
            models: Vec::new(),
            error: None,
            notice: None,
            notice_serial: 0,
            open: false,
            suggest: None,
            suggest_hold: None,
            fetch: Fetch::Idle,
            fetch_serial: 0,
        }
    }

    /// Every field on the page, for the app to watch as they change.
    pub fn all_fields(&self) -> Vec<Entity<TextField>> {
        let mut fields = vec![self.name.clone(), self.address.clone(), self.key.clone()];
        for model in &self.models {
            fields.push(model.id.clone());
            fields.push(model.name.clone());
            fields.push(model.context.clone());
            fields.push(model.output.clone());
        }
        fields
    }

    /// A blank editor, ready for the first model.
    pub fn open_new(&mut self, cx: &mut App) {
        self.clear(cx);
        self.open = true;
        self.set_format(WireFormat::OpenaiChat, cx);
        self.models.push(Self::model_field(cx));
    }

    /// The editor showing a saved connection. Its key field stays empty: blank keeps the key.
    pub fn edit(&mut self, connection: &Connection, cx: &mut App) {
        self.clear(cx);
        self.open = true;
        self.editing = Some(connection.id.clone());
        self.set_format(connection.format, cx);
        self.name.update(cx, |field, cx| field.set_text(&connection.name, cx));
        self.address.update(cx, |field, cx| field.set_text(&connection.base_url, cx));
        for model in &connection.models {
            let context = model.context_window.map(tokens_text);
            self.add_model(&model.id, context.as_deref(), cx);
            if let Some(row) = self.models.last_mut() {
                if let Some(output) = model.max_output {
                    row.output.update(cx, |field, cx| field.set_text(&tokens_text(output), cx));
                }
                if let Some(name) = &model.name {
                    row.name.update(cx, |field, cx| field.set_text(name, cx));
                }
                row.open = false;
                row.accepts_images = model.accepts_images;
                row.format = model.format.filter(|format| *format != connection.format);
                if model.reasons() {
                    row.reasoning = true;
                    row.efforts = model.levels();
                }
            }
        }
        if self.models.is_empty() && connection.chatgpt.is_none() {
            self.models.push(Self::model_field(cx));
        }
    }

    /// Changes the wire format, and the address placeholder that goes with it. Any model override
    /// that now matches the connection's own format collapses back to `None`.
    pub fn set_format(&mut self, format: WireFormat, cx: &mut App) {
        self.format = format;
        for row in &mut self.models {
            if row.format == Some(format) {
                row.format = None;
            }
        }
        self.address.update(cx, |field, cx| field.set_placeholder(format_placeholder(format), cx));
    }

    /// Sets or clears one model's wire-format override. Choosing the connection's own format
    /// clears the override so the model follows the connection again.
    pub fn set_model_format(&mut self, index: usize, format: Option<WireFormat>) {
        if let Some(row) = self.models.get_mut(index) {
            row.format = format.filter(|format| *format != self.format);
        }
    }

    pub fn add_model(&mut self, id: &str, context: Option<&str>, cx: &mut App) {
        let field = Self::model_field(cx);
        if !id.is_empty() {
            field.id.update(cx, |field, cx| field.set_text(id, cx));
        }
        if let Some(context) = context {
            field.context.update(cx, |field, cx| field.set_text(context, cx));
        }
        self.models.push(field);
    }

    /// The Reasoning switch of one model: on starts at version 2's default efforts.
    pub fn toggle_reasoning(&mut self, index: usize) {
        if let Some(row) = self.models.get_mut(index) {
            row.reasoning = !row.reasoning;
            row.efforts = if row.reasoning { DEFAULT_EFFORTS.to_vec() } else { Vec::new() };
        }
    }

    /// The Vision switch of one model.
    pub fn toggle_vision(&mut self, index: usize) {
        if let Some(row) = self.models.get_mut(index) {
            row.accepts_images = !row.accepts_images;
        }
    }

    /// Ticks or unticks one effort. Unticking the last leaves Off.
    pub fn toggle_effort(&mut self, index: usize, effort: Reasoning) {
        if let Some(row) = self.models.get_mut(index) {
            match row.efforts.iter().position(|listed| *listed == effort) {
                Some(at) => {
                    row.efforts.remove(at);
                }
                None => row.efforts.push(effort),
            }
            row.efforts.sort();
            if row.efforts.is_empty() {
                row.efforts.push(Reasoning::Off);
            }
        }
    }

    pub fn remove_model(&mut self, index: usize) {
        if index < self.models.len() {
            self.models.remove(index);
        }
        self.suggest = None;
    }

    /// The rows the user left empty are not part of the connection.
    pub fn prune_blank_models(&mut self, cx: &App) {
        self.models.retain(|row| !row.id.read(cx).text().trim().is_empty());
    }

    /// Back to the overview: the form is forgotten, not kept for next time.
    pub fn close(&mut self, cx: &mut App) {
        self.clear(cx);
    }

    fn clear(&mut self, cx: &mut App) {
        for field in [&self.name, &self.address] {
            field.update(cx, |field, cx| field.set_text("", cx));
        }
        self.clear_key(cx);
        self.models.clear();
        self.waiting = false;
        self.refreshing_plan = false;
        self.editing = None;
        self.format = WireFormat::OpenaiChat;
        self.address.update(cx, |field, cx| field.set_placeholder(format_placeholder(WireFormat::OpenaiChat), cx));
        self.error = None;
        self.notice = None;
        self.notice_serial = self.notice_serial.wrapping_add(1);
        self.open = false;
        self.suggest = None;
        self.suggest_hold = None;
        self.fetch = Fetch::Idle;
        self.fetch_serial = self.fetch_serial.wrapping_add(1);
    }

    /// The row whose model id field is `field`.
    pub fn row_of(&self, field: EntityId) -> Option<usize> {
        self.models.iter().position(|row| row.id.entity_id() == field)
    }

    /// Fills row `index` from the catalogue: its id when one is given, then every fact the
    /// listing knows. Unknown facts leave the row's own values.
    pub fn apply(&mut self, index: usize, id: Option<&str>, suggestion: &Suggestion, cx: &mut App) {
        let fill = catalog::fill(&suggestion.listing);
        let Some(row) = self.models.get_mut(index) else {
            return;
        };
        if let Some(id) = id {
            row.id.update(cx, |field, cx| field.set_text(id, cx));
        }
        // The catalogue's name for it ("GLM 5.3"), unless the user already gave one.
        let listed_name = suggestion.listing.name.trim();
        if !listed_name.is_empty() && row.name.read(cx).text().trim().is_empty() {
            row.name.update(cx, |field, cx| field.set_text(listed_name, cx));
        }
        if let Some(context) = fill.context {
            row.context.update(cx, |field, cx| field.set_text(&tokens_text(context), cx));
        }
        if let Some(output) = fill.output {
            row.output.update(cx, |field, cx| field.set_text(&tokens_text(output), cx));
        }
        if let Some(vision) = fill.vision {
            row.accepts_images = vision;
        }
        if let Some(efforts) = fill.efforts {
            row.reasoning = !saved_efforts(&efforts).is_empty();
            row.efforts = if row.reasoning { efforts } else { Vec::new() };
        }
        let source: SharedString = match suggestion.matched {
            Match::Provider => suggestion.source.clone().into(),
            Match::Maker | Match::Normalised => "the maker's record".into(),
        };
        let id = row.id.read(cx).text().trim().to_string();
        row.filled = Some(Filled { id, source, note: fill.note });
    }

    /// The key a Fetch sends: what was typed, never a saved key shown only for a look (that one
    /// goes through the store, at its own address only).
    pub fn typed_key(&self, cx: &App) -> Option<String> {
        let typed = self.key.read(cx).text().trim().to_string();
        key_change(&typed, self.revealed_key.as_deref()).map(str::to_string)
    }

    /// The models already in the editor, for a fetched list to mark.
    pub fn model_ids(&self, cx: &App) -> HashSet<String> {
        self.models.iter().map(|row| row.id.read(cx).text().trim().to_string()).filter(|id| !id.is_empty()).collect()
    }

    /// The suggestions as the page draws them, under the row whose field they belong to.
    fn suggest_view(&self) -> Option<SuggestView> {
        let suggest = self.suggest.as_ref()?;
        let row = self.row_of(suggest.field)?;
        let rows = suggest
            .matches
            .iter()
            .map(|found| SuggestRow {
                id: found.id.clone().into(),
                name: found.listing.name.clone().into(),
                facts: listing_facts(&found.listing),
                source: match found.matched {
                    Match::Provider => found.source.clone().into(),
                    Match::Maker | Match::Normalised => "models.dev".into(),
                },
            })
            .collect();
        Some(SuggestView { row, rows, selected: suggest.selected })
    }

    /// Fetch models as the page draws it: the filter applied, and at most [`FETCH_SHOWN`] rows.
    fn fetch_view(&self, cx: &App) -> FetchView {
        match &self.fetch {
            Fetch::Idle => FetchView::Idle,
            Fetch::Loading { host } => FetchView::Loading { host: host.clone() },
            Fetch::Failed(message) => FetchView::Failed(message.clone()),
            Fetch::Listed(list) => {
                let filter = list.filter.read(cx).text().trim().to_lowercase();
                let matching: Vec<&Fetched> =
                    list.models.iter().filter(|model| filter.is_empty() || model.id.to_lowercase().contains(&filter)).collect();
                FetchView::Listed {
                    host: list.host.clone(),
                    filter: list.filter.clone(),
                    scroll: list.scroll.clone(),
                    more: matching.len().saturating_sub(FETCH_SHOWN),
                    rows: matching.into_iter().take(FETCH_SHOWN).cloned().collect(),
                    total: list.models.len(),
                    ticked: list.models.iter().filter(|model| model.ticked).count(),
                    addable: list.models.iter().filter(|model| !model.present && !model.ticked).count(),
                }
            }
        }
    }

    /// The only row is blank: a new connection's first, which fetched models replace.
    pub fn only_blank_row(&self, cx: &App) -> bool {
        matches!(self.models.as_slice(), [row] if [&row.id, &row.context, &row.output].iter().all(|field| field.read(cx).text().trim().is_empty()))
    }

    /// The field holds the saved key, only being looked at: neither a change nor a replacement.
    fn key_is_saved(&self, cx: &App) -> bool {
        let text = self.key.read(cx).text();
        self.revealed_key.as_deref().is_some_and(|saved| saved == text.trim())
    }

    /// Puts a saved key in the field plainly, for the user to look at. Until it is edited it is
    /// still the saved key: saving sends none and the form stays as it was.
    pub fn show_saved_key(&mut self, key: &str, cx: &mut App) {
        self.revealed_key = Some(key.to_string());
        self.key.update(cx, |field, cx| {
            field.set_text(key, cx);
            field.set_masked(false, cx);
        });
    }

    /// The eye at the key field: shows what is there, or hides it again. Hiding a saved key that
    /// was only being looked at forgets it; a key the user typed stays, masked.
    pub fn toggle_key_reveal(&mut self, cx: &mut App) {
        if self.key.read(cx).is_masked() {
            self.key.update(cx, |field, cx| field.set_masked(false, cx));
        } else if self.key_is_saved(cx) {
            self.clear_key(cx);
        } else {
            self.key.update(cx, |field, cx| field.set_masked(true, cx));
        }
    }

    /// The key field empty and masked, with nothing remembered from a reveal.
    pub fn clear_key(&mut self, cx: &mut App) {
        self.revealed_key = None;
        self.key.update(cx, |field, cx| {
            field.set_text("", cx);
            field.set_masked(true, cx);
        });
    }

    /// Leaving Settings masks the field again. A saved key that was shown is forgotten; a key the
    /// user typed stays, hidden, and is still there on the way back.
    pub fn put_key_away(&mut self, cx: &mut App) {
        if self.key_is_saved(cx) {
            self.key.update(cx, |field, cx| field.set_text("", cx));
        }
        self.revealed_key = None;
        self.key.update(cx, |field, cx| field.set_masked(true, cx));
    }

    fn model_field(cx: &mut App) -> ModelField {
        ModelField {
            id: cx.new(|cx| TextField::new(Type::Mono, "model-id", cx)),
            name: cx.new(|cx| TextField::new(Type::Ui, "Display name", cx)),
            context: cx.new(|cx| TextField::new(Type::Ui, "200k", cx)),
            output: cx.new(|cx| TextField::new(Type::Ui, "32k", cx)),
            reasoning: false,
            efforts: Vec::new(),
            accepts_images: true,
            format: None,
            open: true,
            summary: None,
            filled: None,
        }
    }

    /// Opens or folds one model's row.
    pub fn toggle_open(&mut self, index: usize) {
        if let Some(row) = self.models.get_mut(index) {
            row.open = !row.open;
        }
    }

    fn values(&self, cx: &App) -> ProviderValues {
        let text = |field: &Entity<TextField>| field.read(cx).text().trim().to_string();
        ProviderValues {
            name: text(&self.name),
            address: text(&self.address),
            key: text(&self.key),
            format: self.format,
            models: self
                .models
                .iter()
                .map(|row| ModelValue {
                    id: text(&row.id),
                    name: text(&row.name),
                    context: text(&row.context),
                    output: text(&row.output),
                    efforts: if row.reasoning { saved_efforts(&row.efforts) } else { Vec::new() },
                    accepts_images: row.accepts_images,
                    format: row.format.filter(|format| *format != self.format),
                })
                .filter(|model| !model.id.is_empty() || !model.context.is_empty() || !model.output.is_empty())
                .collect(),
        }
    }

    /// What the form describes and its key, or the first thing to fix, as a sentence.
    pub fn read(&self, cx: &App, key_required: bool) -> Result<(NewConnection, String), String> {
        let values = self.values(cx);
        if values.name.is_empty() {
            return Err("Give the connection a name.".to_string());
        }
        if values.address.is_empty() {
            return Err("Enter the address of the API.".to_string());
        }
        let mut models = Vec::new();
        let mut seen = HashSet::new();
        for row in &values.models {
            if row.id.is_empty() {
                return Err("Give each model its id, or remove the row.".to_string());
            }
            let context_window = if row.context.is_empty() {
                None
            } else {
                Some(parse_tokens(&row.context).ok_or_else(|| {
                    format!("The context window for {} must be a number of tokens, such as 200000 or 200k.", row.id)
                })?)
            };
            let max_output = if row.output.is_empty() {
                None
            } else {
                Some(parse_tokens(&row.output).ok_or_else(|| {
                    format!("The max output for {} must be a number of tokens, such as 32000 or 32k.", row.id)
                })?)
            };
            if !seen.insert(row.id.clone()) {
                return Err(format!("The model {} is listed twice.", row.id));
            }
            models.push(Model {
                id: row.id.clone(),
                name: (!row.name.is_empty()).then(|| row.name.clone()),
                context_window,
                efforts: row.efforts.clone(),
                accepts_images: row.accepts_images,
                max_output,
                format: row.format,
            });
        }
        if models.is_empty() {
            return Err("Add at least one model.".to_string());
        }
        let key = key_change(&values.key, self.revealed_key.as_deref()).unwrap_or_default().to_string();
        if key_required && !wack_core::is_local_url(&values.address) && key.is_empty() {
            return Err("Enter the API key.".to_string());
        }
        Ok((
            NewConnection {
                name: values.name,
                format: values.format,
                base_url: values.address,
                models,
            },
            key,
        ))
    }

    /// Enough is filled in to try saving.
    fn complete(&self, cx: &App, has_saved_key: bool) -> bool {
        let values = self.values(cx);
        !values.name.is_empty()
            && !values.address.is_empty()
            && values.models.iter().any(|model| !model.id.is_empty())
            && (has_saved_key || !values.key.is_empty() || wack_core::is_local_url(&values.address))
    }

    /// The form differs from the saved connection. A new connection always does.
    pub(crate) fn dirty(&self, cx: &App, saved: Option<&Connection>) -> bool {
        let Some(saved) = saved else {
            return true;
        };
        let values = self.values(cx);
        if key_change(&values.key, self.revealed_key.as_deref()).is_some()
            || values.format != saved.format
            || values.name != saved.name
            || values.address.trim_end_matches('/') != saved.base_url
        {
            return true;
        }
        if values.models.iter().any(|model| model.id.is_empty() && (!model.context.is_empty() || !model.output.is_empty())) {
            return true;
        }
        let models: Vec<&ModelValue> = values.models.iter().filter(|model| !model.id.is_empty()).collect();
        if models.len() != saved.models.len() {
            return true;
        }
        models.iter().zip(&saved.models).any(|(row, saved)| {
            row.id != saved.id
                || row.name != saved.name.as_deref().unwrap_or_default()
                || row.efforts != saved_efforts(&saved.efforts)
                || row.accepts_images != saved.accepts_images
                || row.format != saved.format
                || tokens_changed(&row.context, saved.context_window)
                || tokens_changed(&row.output, saved.max_output)
        })
    }
}

struct ProviderValues {
    name: String,
    address: String,
    key: String,
    format: WireFormat,
    models: Vec<ModelValue>,
}

/// The key a save sends: what the user typed, except a saved key they only asked to see.
fn key_change<'a>(typed: &'a str, shown_saved: Option<&str>) -> Option<&'a str> {
    (!typed.is_empty() && Some(typed) != shown_saved).then_some(typed)
}

/// A token count as typed differs from the saved one.
fn tokens_changed(text: &str, saved: Option<u64>) -> bool {
    match (text, saved) {
        ("", None) => false,
        (text, Some(saved)) => parse_tokens(text) != Some(saved),
        _ => true,
    }
}

struct ModelValue {
    id: String,
    name: String,
    context: String,
    output: String,
    efforts: Vec<Reasoning>,
    accepts_images: bool,
    format: Option<WireFormat>,
}

/// "200000", "200k", "1M", "1.5m" in tokens.
pub fn parse_tokens(text: &str) -> Option<u64> {
    let text = text.trim().replace(['_', ','], "");
    let (number, scale) = match text.chars().last()?.to_ascii_lowercase() {
        'k' => (&text[..text.len() - 1], 1_000.),
        'm' => (&text[..text.len() - 1], 1_000_000.),
        _ => (text.as_str(), 1.),
    };
    let value: f64 = number.trim().parse().ok()?;
    (value > 0.).then(|| (value * scale).round() as u64)
}

pub fn format_name(format: WireFormat) -> &'static str {
    match format {
        WireFormat::OpenaiChat => "Chat Completions",
        WireFormat::OpenaiResponses => "OpenAI Responses",
        WireFormat::AnthropicMessages => "Anthropic Messages",
        WireFormat::GoogleGenerativeAi => "Google Gemini",
        WireFormat::MistralConversations => "Mistral",
    }
}

fn format_short(format: WireFormat) -> &'static str {
    match format {
        WireFormat::OpenaiChat => "Chat",
        WireFormat::OpenaiResponses => "Responses",
        WireFormat::AnthropicMessages => "Anthropic",
        WireFormat::GoogleGenerativeAi => "Google",
        WireFormat::MistralConversations => "Mistral",
    }
}

fn format_hint(format: WireFormat) -> &'static str {
    match format {
        WireFormat::OpenaiChat => "Most servers speak this. /chat/completions is added to the address for you.",
        WireFormat::OpenaiResponses => "OpenAI’s Responses API. /responses is added to the address for you.",
        WireFormat::AnthropicMessages => "Anthropic’s Messages API. /v1/messages is added for you.",
        WireFormat::GoogleGenerativeAi => "Google’s Gemini API. /models/<id>:streamGenerateContent is added for you.",
        WireFormat::MistralConversations => "Mistral’s API. /v1/chat/completions is added for you.",
    }
}

fn format_placeholder(format: WireFormat) -> &'static str {
    match format {
        WireFormat::OpenaiChat | WireFormat::OpenaiResponses => "https://api.example.com/v1",
        WireFormat::AnthropicMessages => "https://api.anthropic.com",
        WireFormat::GoogleGenerativeAi => "https://generativelanguage.googleapis.com/v1beta",
        WireFormat::MistralConversations => "https://api.mistral.ai",
    }
}

/// The host a connection talks to, for the overview and the editor's head.
pub(crate) fn host_of(url: &str) -> String {
    let without_scheme = url.trim().split_once("://").map(|(_, rest)| rest).unwrap_or(url.trim());
    without_scheme.split('/').next().unwrap_or(without_scheme).to_string()
}

/// A token count as the editor shows it, as short as it can be while [`parse_tokens`] still
/// reads it back exactly: 1M, 1.5M, 200k, 204.8k, 131072.
fn tokens_text(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000_000 && tokens.is_multiple_of(100_000) {
        format!("{}.{}M", tokens / 1_000_000, tokens % 1_000_000 / 100_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(100) {
        format!("{}.{}k", tokens / 1_000, tokens % 1_000 / 100)
    } else {
        tokens.to_string()
    }
}

/// A token count rounded for reading, never for saving: 1.05M, 393.2k, 128k.
fn tokens_about(tokens: u64) -> String {
    let trim = |text: String| if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.').to_string() } else { text };
    if tokens >= 1_000_000 {
        format!("{}M", trim(format!("{:.2}", tokens as f64 / 1_000_000.)))
    } else if tokens >= 1_000 {
        format!("{}k", trim(format!("{:.1}", tokens as f64 / 1_000.)))
    } else {
        tokens.to_string()
    }
}

/// A connection as its row shows it.
#[derive(Clone, Debug)]
pub struct ConnectionRow {
    pub connection: Connection,
    /// A key is kept for it. The key itself is not part of a row.
    pub has_key: bool,
}

/// The connection editor, as the page shows it.
#[derive(Clone)]
pub struct ProviderEditor {
    pub plan: Option<wack_core::chatgpt::Config>,
    pub waiting: bool,
    pub refreshing_plan: bool,
    /// The saved connection being edited; `None` while adding one.
    pub editing: Option<String>,
    /// Whether a saved connection is switched on; `None` while adding one.
    pub enabled: Option<bool>,
    pub has_saved_key: bool,
    /// The address points at this Mac (loopback), so an API key is optional.
    pub is_local: bool,
    /// The key field is showing its text instead of bullets.
    pub key_revealed: bool,
    /// What it shows is the saved key, only being looked at.
    pub key_from_store: bool,
    /// The key field holds something: what was typed, or the saved key.
    pub key_has_text: bool,
    /// There is a key to look at: a saved one, or one typed into the field.
    pub key_present: bool,
    pub name: Entity<TextField>,
    pub address: Entity<TextField>,
    pub key: Entity<TextField>,
    pub format: WireFormat,
    pub models: Vec<ModelField>,
    pub title: SharedString,
    pub host: SharedString,
    pub model_count: usize,
    pub error: Option<SharedString>,
    pub notice: Option<SharedString>,
    pub dirty: bool,
    pub complete: bool,
    /// The catalogue's suggestions under one row's id field.
    pub suggest: Option<SuggestView>,
    pub fetch: FetchView,
}

/// Everything the page shows.
#[derive(Clone)]
pub struct ProvidersData {
    pub waiting: bool,
    pub connections: Vec<ConnectionRow>,
    pub editor: Option<ProviderEditor>,
    /// A failure from the overview: switching or removing a connection.
    pub error: Option<SharedString>,
    /// The model catalogue's card on the overview.
    pub catalog: Option<CatalogLine>,
    /// Automatically retry transient provider errors (gateway timeouts, rate limits, dropped streams).
    pub auto_retry: bool,
}

impl ProvidersData {
    pub fn new(connections: &[Connection], has_key: impl Fn(&str) -> bool, form: &ProviderForm, cx: &App) -> Self {
        let rows: Vec<ConnectionRow> = connections
            .iter()
            .map(|connection| ConnectionRow { connection: connection.clone(), has_key: has_key(&connection.id) })
            .collect();
        let editor = form.open.then(|| {
            let saved = form.editing.as_deref().and_then(|id| rows.iter().find(|row| row.connection.id == id)).cloned();
            let values = form.values(cx);
            let title: SharedString = if values.name.is_empty() { "New connection".into() } else { values.name.clone().into() };
            let host = host_of(&values.address);
            let host: SharedString = if host.is_empty() { "No address yet".into() } else { host.into() };
            let key = form.key.read(cx);
            let key_revealed = !key.is_masked();
            let key_from_store = form.key_is_saved(cx);
            ProviderEditor {
                plan: saved.as_ref().and_then(|row| row.connection.chatgpt.clone()),
                waiting: form.waiting,
                refreshing_plan: form.refreshing_plan,
                editing: form.editing.clone(),
                enabled: saved.as_ref().map(|row| row.connection.enabled),
                has_saved_key: saved.as_ref().is_some_and(|row| row.has_key),
                is_local: wack_core::is_local_url(&values.address),
                key_revealed,
                key_from_store,
                key_present: saved.as_ref().is_some_and(|row| row.has_key) || !values.key.is_empty(),
                key_has_text: !values.key.is_empty(),
                name: form.name.clone(),
                address: form.address.clone(),
                key: form.key.clone(),
                format: form.format,
                // Each row's summary from its own fields: `values` leaves blank rows out, so
                // pairing the two lists would shift every summary after a blank row.
                models: form
                    .models
                    .iter()
                    .map(|row| {
                        let text = |field: &Entity<TextField>| SharedString::from(field.read(cx).text().trim().to_string());
                        // Counts round for reading (131072 → 131.1k); text that isn't one stays as typed.
                        let count = |field: &Entity<TextField>| {
                            let typed = text(field);
                            parse_tokens(&typed).map(|tokens| tokens_about(tokens).into()).unwrap_or(typed)
                        };
                        let summary = ModelSummary { id: text(&row.id), name: text(&row.name), context: count(&row.context), output: count(&row.output) };
                        ModelField { summary: Some(summary), ..row.clone() }
                    })
                    .collect(),
                title,
                host,
                model_count: values.models.iter().filter(|model| !model.id.is_empty()).count(),
                error: form.error.clone(),
                notice: form.notice.clone(),
                dirty: form.dirty(cx, saved.as_ref().map(|row| &row.connection)),
                complete: form.complete(cx, saved.as_ref().is_some_and(|row| row.has_key || row.connection.chatgpt.is_some())),
                suggest: form.suggest_view(),
                fetch: form.fetch_view(cx),
            }
        });
        Self {
            waiting: form.waiting,
            connections: rows,
            editor,
            error: form.error.clone().filter(|_| !form.open),
            catalog: None,
            auto_retry: true,
        }
    }

    /// The page with the model catalogue's card on its overview.
    pub fn with_catalog(mut self, line: CatalogLine) -> Self {
        self.catalog = Some(line);
        self
    }

    /// Sets the auto-retry toggle state on the overview.
    pub fn with_auto_retry(mut self, enabled: bool) -> Self {
        self.auto_retry = enabled;
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Section {
    #[default]
    Appearance,
    Providers,
    Prompts,
    Tools,
    Memory,
    Skills,
    Commands,
    Subagents,
    Git,
    Integrations,
    Mcp,
    Web,
    Browser,
    Computer,
    Developer,
}

impl Section {
    pub const ALL: [Section; 15] = [
        Section::Appearance,
        Section::Providers,
        Section::Prompts,
        Section::Tools,
        Section::Memory,
        Section::Skills,
        Section::Commands,
        Section::Subagents,
        Section::Git,
        Section::Integrations,
        Section::Mcp,
        Section::Web,
        Section::Browser,
        Section::Computer,
        Section::Developer,
    ];

    /// The section's icon in the navigation, as version 2 drew them.
    pub fn icon(self) -> Icon {
        match self {
            Section::Appearance => Icon::Palette,
            Section::Providers => Icon::Key,
            Section::Prompts => Icon::Pencil,
            Section::Tools => Icon::Hammer,
            Section::Memory => Icon::Brain,
            Section::Skills => Icon::Book,
            Section::Commands => Icon::Slash,
            Section::Subagents => Icon::Duck,
            Section::Git => Icon::Branch,
            Section::Integrations => Icon::Plug,
            Section::Mcp => Icon::Plug,
            Section::Web => Icon::Globe,
            Section::Browser => Icon::Window,
            Section::Computer => Icon::Cursor,
            Section::Developer => Icon::Activity,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Section::Appearance => "Appearance",
            Section::Providers => "Providers",
            Section::Prompts => "Prompts",
            Section::Tools => "Tools",
            Section::Memory => "Memory",
            Section::Skills => "Skills",
            Section::Commands => "Commands",
            Section::Subagents => "Sub-agents",
            Section::Git => "Git",
            Section::Integrations => "Integrations",
            Section::Mcp => "MCP servers",
            Section::Web => "Web",
            Section::Browser => "Browser",
            Section::Computer => "Computer use",
            Section::Developer => "Developer",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Section::Appearance => "section-appearance",
            Section::Providers => "section-providers",
            Section::Prompts => "section-prompts",
            Section::Tools => "section-tools",
            Section::Memory => "section-memory",
            Section::Skills => "section-skills",
            Section::Commands => "section-commands",
            Section::Subagents => "section-subagents",
            Section::Git => "section-git",
            Section::Integrations => "section-integrations",
            Section::Mcp => "section-mcp",
            Section::Web => "section-web",
            Section::Browser => "section-browser",
            Section::Computer => "section-computer",
            Section::Developer => "section-developer",
        }
    }
}

/// A section in the navigation, and its name there.
type Entry = (Section, &'static str);

/// The hidden Developer navigation group, shown only after the 5-click duck + version unlock.
const DEVELOPER_GROUP: (&str, &[Entry]) = ("Developer", &[(Section::Developer, "Developer")]);

/// The navigation's groups, in the sidebar and heading a page shown without it.
const GROUPS: [(&str, &[Entry]); 4] = [
    ("Look", &[(Section::Appearance, "Appearance")]),
    ("Models", &[(Section::Providers, "Providers"), (Section::Prompts, "Prompts")]),
    (
        "Agent",
        &[(Section::Tools, "Tools"), (Section::Memory, "Memory"), (Section::Skills, "Skills"), (Section::Commands, "Commands"), (Section::Subagents, "Sub-agents"), (Section::Git, "Git")],
    ),
    (
        "Reach",
        &[(Section::Integrations, "Integrations"), (Section::Mcp, "MCP servers"), (Section::Web, "Web"), (Section::Browser, "Browser"), (Section::Computer, "Computer use")],
    ),
];

/// Everything the Settings page shows.
#[derive(Clone)]
pub struct SettingsData {
    pub section: Section,
    pub providers: ProvidersData,
    pub appearance: AppearanceData,
    pub prompts: crate::prompts_page::PromptsData,
    pub tools: crate::tools_page::ToolsData,
    pub memory: crate::memory_page::MemoryData,
    pub skills: crate::skills_page::SkillsData,
    pub commands: crate::commands_page::CommandsData,
    pub subagents: crate::subagents_page::SubagentsData,
    pub git: crate::git_page::GitData,
    pub integrations: crate::integrations_page::IntegrationsData,
    pub web: crate::web_page::WebData,
    pub mcp: crate::mcp_page::McpData,
    pub browser: crate::browser_page::BrowserData,
    pub computer: crate::computer_page::ComputerData,
    pub developer: crate::dev_page::DeveloperData,
    /// Whether `Settings › Developer` is unlocked and shown in the navigation.
    pub dev_unlocked: bool,
    /// Subtle countdown hint shown above the duck + version footer during the 5-click unlock.
    pub version_hint: Option<SharedString>,
}

/// The title strip's words: `Settings › Providers`.
/// Over a picture the strip's words sit on `ground`, the panes' glass, so they read on the frame.
pub fn strip(section: Section, inset: Pixels, ground: Option<gpui::Hsla>, theme: &Theme) -> impl IntoElement {
    let pill = |content: gpui::Div| content.h(px(28.)).px(px(12.)).rounded_full().flex().items_center().when_some(ground, |pill, ground| pill.bg(ground));
    div()
        .size_full()
        .pl((inset - px(12.)).max(px(4.)))
        .pr(px(4.))
        .flex()
        .items_center()
        .typography(Type::UiStrong)
        .child(
            pill(div().gap(px(8.)))
                .child(div().text_color(theme.text_dim).child("Settings"))
                .child(div().text_color(theme.text_faint).child("›"))
                .child(div().text_color(theme.text).child(section.name())),
        )
        .child(div().flex_1())
        .child(pill(div()).typography(Type::Small).text_color(theme.text_faint).child("esc to close"))
}

/// The navigation, in the sidebar's pane while Settings is open: back to the chats, then the
/// sections in their groups. `connections` is counted beside Providers.
/// A connection as the navigation lists it under Providers: its id, name, whether it is on, and
/// whether its editor is the one open.
#[derive(Clone)]
pub struct NavConnection {
    pub id: String,
    pub name: SharedString,
    pub enabled: bool,
    pub open: bool,
}

impl NavConnection {
    pub fn list(providers: &ProvidersData) -> Vec<NavConnection> {
        let open = providers.editor.as_ref().and_then(|editor| editor.editing.clone());
        providers
            .connections
            .iter()
            .map(|row| NavConnection {
                id: row.connection.id.clone(),
                name: row.connection.name.clone().into(),
                enabled: row.connection.usable(),
                open: open.as_deref() == Some(row.connection.id.as_str()),
            })
            .collect()
    }
}

pub fn nav(
    section: Section,
    connections: Vec<NavConnection>,
    prompt_count: usize,
    dev_unlocked: bool,
    version_hint: Option<SharedString>,
    theme: &Theme,
) -> impl IntoElement {
    let count = connections.len();
    let back = div()
        .id("settings-back")
        .h(px(30.))
        .px(px(10.))
        .rounded_full()
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .hover(|row| row.bg(theme.hover))
        .on_click(dispatch(CloseSettings))
        .child(Icon::ChevronRight.view(px(13.), theme.text_dim).with_transformation(Transformation::rotate(radians(PI))))
        .child(div().flex_1().typography(Type::Ui).text_color(theme.text_soft).child("Back to chats"))
        .child(div().typography(Type::Small).text_color(theme.text_faint).child("esc"))
        .tag("settings-back");

    let mut groups: Vec<(&str, &[Entry])> = GROUPS.to_vec();
    if dev_unlocked {
        groups.push(DEVELOPER_GROUP);
    }

    let mut list = div().flex().flex_col().gap(px(1.)).px(px(10.)).pb(px(16.));
    for (group, entries) in groups {
        list = list.child(div().px(px(10.)).pt(px(16.)).pb(px(4.)).typography(Type::Label).text_color(theme.text_dim).child(group));
        for (target, name) in entries.iter().copied() {
            let row = div().h(px(30.)).px(px(10.)).rounded_full().flex().items_center().gap(px(8.));
            let lit = target == section;
            list = list.child(
                row.id(SharedString::from(format!("section-{name}")))
                    .cursor_pointer()
                    .when(lit, |row| row.bg(theme.accent_wash))
                    .when(!lit, |row| row.hover(|row| row.bg(theme.hover)))
                    .on_click(dispatch(OpenSettingsSection { section: target }))
                    .child(target.icon().view(px(14.), if lit { theme.accent_text } else { theme.text_dim }))
                    .child(
                        div()
                            .flex_1()
                            .typography(if lit { Type::UiStrong } else { Type::Ui })
                            .text_color(if lit { theme.accent_text } else { theme.text_soft })
                            .child(name),
                    )
                    .when(target == Section::Providers && count > 0, |row| {
                        row.child(div().typography(Type::Small).text_color(theme.text_faint).child(count.to_string()))
                    })
                    .when(target == Section::Prompts && prompt_count > 0, |row| {
                        row.child(div().typography(Type::Small).text_color(theme.text_faint).child(prompt_count.to_string()))
                    })
                    .tag(target.tag())
                    .into_any_element(),
            );
            // On Providers the navigation opens up with every connection beneath it, as version
            // 2's did: each opens its editor.
            if target == Section::Providers && section == Section::Providers && !connections.is_empty() {
                let mut sub = div().flex().flex_col().gap(px(1.)).ml(px(17.)).pl(px(10.)).border_l_1().border_color(theme.border).my(px(2.));
                for connection in &connections {
                    let id = connection.id.clone();
                    sub = sub.child(
                        div()
                            .id(SharedString::from(format!("nav-connection-{}", connection.id)))
                            .h(px(26.))
                            .px(px(10.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .gap(px(8.))
                            .cursor_pointer()
                            .when(connection.open, |row| row.bg(theme.hover))
                            .when(!connection.open, |row| row.hover(|row| row.bg(theme.hover)))
                            .on_click(move |_, window, cx| window.dispatch_action(Box::new(EditConnection { id: id.clone() }), cx))
                            .child(div().flex_none().size(px(6.)).rounded_full().bg(if connection.enabled { theme.success } else { theme.text_faint }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .typography(Type::Small)
                                    .text_color(if connection.open { theme.text } else if connection.enabled { theme.text_soft } else { theme.text_faint })
                                    .child(connection.name.clone()),
                            ),
                    );
                }
                list = list.child(crate::motion::enter("nav-connections", sub));
            }
        }
    }
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .child(div().flex_none().px(px(10.)).pt(px(4.)).child(back))
        .child(div().flex_1().min_h_0().child(crate::pixel_scroll::PixelScroll::new("settings-nav", list)))
        .child(version_footer("settings-version-footer", version_hint, theme))
}

/// Pinned footer at the bottom of Settings' sidebar: the WackCode duck and app version.
/// Five clicks unlock `Settings › Developer`.
fn version_footer(id: &'static str, hint: Option<SharedString>, theme: &Theme) -> impl IntoElement {
    div()
        .flex_none()
        .px(px(10.))
        .pt(px(6.))
        .pb(px(12.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(4.))
        .when_some(hint, |foot, hint| {
            foot.child(
                div()
                    .px(px(10.))
                    .typography(Type::Small)
                    .text_color(theme.accent_text)
                    .child(hint)
                    .tag("settings-version-hint"),
            )
        })
        .child(
            div()
                .id(id)
                .h(px(30.))
                .px(px(10.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(8.))
                .cursor_pointer()
                .hover(|row| row.bg(theme.hover))
                .on_click(dispatch(ClickVersionFooter))
                .child(Icon::Duck.view(px(14.), theme.text_dim))
                .child(div().flex_1().typography(Type::Ui).text_color(theme.text_soft).child("WackCode"))
                .child(div().typography(Type::Small).text_color(theme.text_faint).child(crate::dev_page::app_version_badge()))
                .tag(id),
        )
}

/// Below this stage width the connection editor's Name and API format stack, so the format
/// choice has room for all three of its words.
pub const FORM_STACK_BELOW: f32 = 820.;

/// The page, centred on the stage. With the sidebar put away the sections are a row of pills
/// above it instead (`inline_nav`), since the sidebar's pane is where they otherwise live.
/// A connection being edited keeps a save bar at the foot, below the scrolling page.
pub fn page(data: SettingsData, inline_nav: bool, narrow: bool, stack_form: bool, theme: &Theme) -> impl IntoElement {
    let section = data.section;
    let dev_unlocked = data.dev_unlocked;
    let version_hint = data.version_hint.clone();
    // Without the sidebar the navigation's groups head the page, one track each, so a narrow
    // window wraps them onto another line rather than cutting the last sections off.
    let nav = inline_nav.then(|| {
        let mut groups: Vec<(&str, &[Entry])> = GROUPS.to_vec();
        if dev_unlocked {
            groups.push(DEVELOPER_GROUP);
        }
        div().pb(px(26.)).flex().flex_wrap().gap(px(8.)).children(
            groups.into_iter().map(|(group, entries)| segmented(group, entries, section, |section| Box::new(OpenSettingsSection { section }), theme)),
        )
    });
    let editor = data.providers.editor.clone();
    let prompt_editor = data.prompts.editor.clone();
    let content = match section {
        Section::Appearance => appearance_page::page(data.appearance, theme).into_any_element(),
        Section::Providers => providers(data.providers, stack_form, theme).into_any_element(),
        Section::Prompts => crate::prompts_page::page(data.prompts, theme),
        Section::Tools => crate::tools_page::page(data.tools, theme).into_any_element(),
        Section::Memory => crate::memory_page::page(data.memory, theme),
        Section::Skills => crate::skills_page::page(data.skills, theme),
        Section::Commands => crate::commands_page::page(data.commands, theme),
        Section::Subagents => crate::subagents_page::page(data.subagents, theme),
        Section::Git => crate::git_page::page(data.git, theme).into_any_element(),
        Section::Integrations => crate::integrations_page::page(data.integrations, theme).into_any_element(),
        Section::Mcp => crate::mcp_page::page(data.mcp, theme),
        Section::Web => crate::web_page::page(data.web, theme),
        Section::Browser => crate::browser_page::page(data.browser, theme).into_any_element(),
        Section::Computer => crate::computer_page::page(data.computer, theme).into_any_element(),
        Section::Developer => crate::dev_page::page(data.developer, theme).into_any_element(),
    };
    let inline_version = inline_nav.then(|| div().pt(px(28.)).child(version_footer("settings-version-footer-inline", version_hint, theme)));
    let footer = if section == Section::Providers {
        editor.as_ref().and_then(|editor| save_bar(editor, narrow, theme))
    } else if section == Section::Prompts {
        prompt_editor.as_ref().and_then(|editor| crate::prompts_page::save_bar(editor, narrow, theme))
    } else {
        None
    };
    let padding = px(if narrow { 24. } else { 48. });
    div()
        .id("settings-page")
        .size_full()
        .flex()
        .flex_col()
        .child(
            // Scrolled on whole pixels, so its cards and words move as one (`pixel_scroll.rs`).
            div().flex_1().min_h_0().w_full().child(crate::pixel_scroll::PixelScroll::new(
                "settings-body",
                div()
                    .w_full()
                    .px(padding)
                    .pt(px(28.))
                    .pb(px(64.))
                    .flex()
                    .justify_center()
                    .child(div().flex_1().min_w_0().max_w(px(PAGE_WIDTH)).flex().flex_col().children(nav).child(content).children(inline_version)),
            )),
        )
        .children(footer)
}

fn providers(data: ProvidersData, stack_form: bool, theme: &Theme) -> impl IntoElement {
    match data.editor {
        Some(editor) => editor_page(&editor, stack_form, theme).into_any_element(),
        None => overview(data, theme).into_any_element(),
    }
}

/// The connections and the way to add one.
fn overview(data: ProvidersData, theme: &Theme) -> impl IntoElement {
    let empty = data.connections.is_empty();
    let on = data.connections.iter().filter(|row| row.connection.usable()).count();
    let mut list = None;
    if !empty {
        let mut connections = card(Some("Connections"), Some(format!("{on} on").into()), Some("Off keeps the connection and hides its models"), theme);
        for (index, row) in data.connections.iter().enumerate() {
            connections = connections.child(connection_row(index, row, theme));
        }
        list = Some(connections);
    }
    let retry_control = div()
        .id("auto-retry")
        .cursor_pointer()
        .on_click(dispatch(ToggleAutoRetry))
        .child(switch(data.auto_retry, theme))
        .tag("auto-retry");
    let retries_card = card(Some("Reliability"), None, None, theme).child(
        crate::settings_kit::row(
            "Auto-retry transient errors",
            Some("Automatically retry gateway timeouts, rate limits and dropped connections with increasing delays (1s, 3s, 8s, 16s, 30s) so work does not stall."),
        )
        .control(retry_control)
        .view(theme),
    );
    div()
        .flex()
        .flex_col()
        .gap(px(18.))
        .child(staged_head(Section::Providers, 
            "Providers",
            "Connect a ChatGPT plan, an API or a server on your Mac. Credentials stay on this Mac and go only to their provider.",
            None,
            theme,
        ))
        .when_some(data.error, |page, error| page.child(div().typography(Type::Ui).text_color(theme.danger).child(error)))
        .children(list)
        .child(add_connection(empty, data.waiting, theme))
        .child(retries_card)
        .when_some(data.catalog, |page, line| page.child(catalog_card(&line, theme)))
}

fn add_connection(empty: bool, waiting: bool, theme: &Theme) -> impl IntoElement {
    let title = if empty { "Connect your first model" } else { "Add a connection" };
    let note: SharedString = if empty {
        "Choose how to connect your first model.".into()
    } else {
        "Use another account or add a provider.".into()
    };
    let tile = div()
        .id("new-connection")
        .cursor_pointer()
        .p(px(14.))
        .rounded(px(12.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.window)
        .hover(|tile| tile.bg(theme.hover).border_color(theme.border_strong))
        .on_click(dispatch(OpenConnectionForm))
        .flex()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .flex_none()
                .size(px(34.))
                .rounded_full()
                .bg(theme.accent_wash)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::Key.view(px(16.), theme.accent_text)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(div().typography(Type::UiStrong).text_color(theme.text).child("API key"))
                .child(div().typography(Type::Small).text_color(theme.text_dim).child(
                    "Chat, Responses, Anthropic, Google Gemini or Mistral: a provider’s API, a gateway, or a server on your Mac.",
                )),
        )
        .child(Icon::ChevronRight.view(px(14.), theme.text_faint))
        .tag("new-connection");
    card(Some(title), None, None, theme).child(
        div()
            .px(px(18.))
            .pb(px(18.))
            .flex()
            .flex_col()
            .gap(px(11.))
            .child(div().typography(Type::Small).text_color(theme.text_faint).child(note))
            .child(
                div().id("connect-chatgpt").p(px(14.)).rounded(px(12.)).border_1().border_color(theme.border)
                    .bg(theme.window).flex().items_center().gap(px(12.))
                    .when(!waiting, |tile| tile.cursor_pointer()
                        .hover(|tile| tile.bg(theme.hover).border_color(theme.border_strong)).on_click(dispatch(ConnectChatGpt)))
                    .child(div().flex_none().size(px(34.)).rounded_full().bg(theme.hover).flex().items_center().justify_center()
                        .child(crate::brand::view(crate::brand::Brand::Openai, px(20.), theme)))
                    .child(div().flex_1().min_w_0().flex().flex_col().gap(px(3.))
                        .child(div().typography(Type::UiStrong).text_color(theme.text)
                            .child(if waiting { "Waiting for ChatGPT…" } else { "Continue with ChatGPT" }))
                        .child(div().typography(Type::Small).text_color(theme.text_dim).child(if waiting {
                            "Finish signing in through your browser, then return here."
                        } else {
                            "Use your eligible plan or credits. WackCode saves account details on this Mac and sends chat context and tool results to OpenAI."
                        })))
                    .when(!waiting, |tile| tile.child(Icon::ChevronRight.view(px(14.), theme.text_faint)))
                    .when(waiting, |tile| tile.child(cancel_login(false)))
                    .tag("connect-chatgpt"),
            )
            .child(tile),
    )
}

/// Tags for the automation socket, which takes only fixed names.
const ROW_TAGS: [&str; 4] = ["connection-row-0", "connection-row-1", "connection-row-2", "connection-row-3"];
const SWITCH_TAGS: [&str; 4] = ["switch-connection-0", "switch-connection-1", "switch-connection-2", "switch-connection-3"];
const REMOVE_MODEL_TAGS: [&str; 12] = [
    "remove-model-0", "remove-model-1", "remove-model-2", "remove-model-3", "remove-model-4", "remove-model-5", "remove-model-6", "remove-model-7",
    "remove-model-8", "remove-model-9", "remove-model-10", "remove-model-11",
];
const MODEL_ID_TAGS: [&str; 12] = [
    "model-id-0", "model-id-1", "model-id-2", "model-id-3", "model-id-4", "model-id-5", "model-id-6", "model-id-7", "model-id-8", "model-id-9",
    "model-id-10", "model-id-11",
];
const MODEL_NAME_TAGS: [&str; 12] = [
    "model-name-0", "model-name-1", "model-name-2", "model-name-3", "model-name-4", "model-name-5", "model-name-6", "model-name-7",
    "model-name-8", "model-name-9", "model-name-10", "model-name-11",
];
const MODEL_CONTEXT_TAGS: [&str; 12] = [
    "model-context-0", "model-context-1", "model-context-2", "model-context-3", "model-context-4", "model-context-5", "model-context-6",
    "model-context-7", "model-context-8", "model-context-9", "model-context-10", "model-context-11",
];
const MODEL_OUTPUT_TAGS: [&str; 12] = [
    "model-output-0", "model-output-1", "model-output-2", "model-output-3", "model-output-4", "model-output-5", "model-output-6",
    "model-output-7", "model-output-8", "model-output-9", "model-output-10", "model-output-11",
];

fn connection_row(index: usize, row: &ConnectionRow, theme: &Theme) -> impl IntoElement {
    let connection = &row.connection;
    let on = connection.enabled;
    let can_switch = connection.chatgpt.as_ref().is_none_or(|p| p.status == wack_core::chatgpt::Status::Connected);
    let (state, state_ink) = if can_switch && !on {
        ("Off", theme.text_faint)
    } else if let Some(plan) = &connection.chatgpt {
        (plan.status.label(), theme.text_dim)
    } else if row.has_key {
        ("Key saved", theme.text_faint)
    } else if wack_core::is_local_url(&connection.base_url) {
        ("Local", theme.text_faint)
    } else {
        ("No key", theme.warning)
    };
    let count = connection.models.len();
    let models = format!("{count} model{}", if count == 1 { "" } else { "s" });
    let id = connection.id.clone();
    let switch_id = connection.id.clone();
    div()
        .id(("connection", index))
        .px(px(18.))
        .py(px(13.))
        .cursor_pointer()
        .when(index > 0, |row| row.border_t_1().border_color(theme.border))
        .flex()
        .items_center()
        .gap(px(14.))
        .hover(|row| row.bg(theme.hover))
        .on_click(dispatch(EditConnection { id }))
        .child(monogram(&connection.name, on && can_switch, false, theme))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .typography(Type::UiStrong)
                        .text_color(if on { theme.text } else { theme.text_dim })
                        .truncate()
                        .child(connection.name.clone()),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(div().flex_none().typography(Type::Small).text_color(theme.text_dim).child(if connection.chatgpt.is_some() { "ChatGPT plan" } else { format_name(connection.format) }))
                        .child(div().flex_none().typography(Type::Small).text_color(theme.text_faint).child("·"))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .typography(Type::Mono)
                                .text_color(theme.text_faint)
                                .child(host_of(&connection.base_url)),
                        ),
                ),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .items_end()
                .gap(px(2.))
                .child(div().typography(Type::Small).text_color(state_ink).child(state))
                .child(div().typography(Type::Small).text_color(if count == 0 { theme.warning } else { theme.text_faint }).child(models)),
        )
        .child(Icon::ChevronRight.view(px(14.), theme.text_faint))
        .when(can_switch, |row| row.child(
            div()
                .id(("switch-connection", index))
                .flex_none()
                .cursor_pointer()
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    window.dispatch_action(Box::new(SwitchConnection { id: switch_id.clone(), on: !on }), cx);
                })
                .child(switch(on, theme))
                .tag(SWITCH_TAGS.get(index).copied().unwrap_or("switch-connection")),
        ))
        .tag(ROW_TAGS.get(index).copied().unwrap_or("connection-row"))
}

/// One connection: its head, its fields, and its models.
fn editor_page(editor: &ProviderEditor, stack_form: bool, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .child(back_link(theme))
        .child(editor_head(editor, theme))
        .when(editor.plan.is_none(), |page| page.child(connection_card(editor, stack_form, theme)))
        .when_some(editor.plan.as_ref(), |page, plan| page.child(chatgpt_card(editor, plan, theme)))
        .when(editor.plan.as_ref().is_none_or(|p| p.status == wack_core::chatgpt::Status::Connected && !editor.models.is_empty()), |page|
            page.child(div().pt(px(18.)).child(models_card(editor, theme))))
}

fn back_link(theme: &Theme) -> impl IntoElement {
    div()
        .id("back-connections")
        .flex_none()
        .flex()
        .items_center()
        .gap(px(6.))
        .pb(px(18.))
        .cursor_pointer()
        .typography(Type::Ui)
        .text_color(theme.text_dim)
        .hover(|link| link.text_color(theme.text))
        .on_click(dispatch(CloseConnectionForm))
        .child(Icon::ChevronRight.view(px(13.), theme.text_faint).with_transformation(Transformation::rotate(radians(PI))))
        .child("All connections")
        .tag("back-connections")
}

fn editor_head(editor: &ProviderEditor, theme: &Theme) -> impl IntoElement {
    let switch = match (editor.editing.clone(), editor.enabled) {
        (Some(id), Some(on)) if editor.plan.as_ref().is_none_or(|plan| plan.status == wack_core::chatgpt::Status::Connected) => Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(10.))
                .child(div().typography(Type::Small).text_color(theme.text_dim).child("Use this connection"))
                .child(
                    div()
                        .id("switch-editor")
                        .cursor_pointer()
                        .on_click(move |_, window, cx| window.dispatch_action(Box::new(SwitchConnection { id: id.clone(), on: !on }), cx))
                        .child(switch(on, theme))
                        .tag("switch-editor"),
                ),
        ),
        _ => None,
    };
    div()
        .flex()
        .items_center()
        .gap(px(16.))
        .pb(px(22.))
        .child(monogram(&editor.title, editor.enabled.unwrap_or(true), true, theme))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(div().typography(Type::Title).text_color(theme.text).truncate().child(editor.title.clone()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .child(div().flex_none().typography(Type::Small).text_color(theme.text_dim).child(format_name(editor.format)))
                        .child(div().flex_none().typography(Type::Small).text_color(theme.text_faint).child("·"))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .typography(Type::Mono)
                                .text_color(theme.text_faint)
                                .child(editor.host.clone()),
                        ),
                )
                .child(editor_status(editor, theme)),
        )
        .children(switch)
}

fn editor_status(editor: &ProviderEditor, theme: &Theme) -> impl IntoElement {
    let (state, ink) = match editor.enabled {
        Some(false) if editor.plan.as_ref().is_none_or(|plan| plan.status == wack_core::chatgpt::Status::Connected) => ("Off", theme.text_dim),
        _ if editor.plan.is_some() => (editor.plan.as_ref().unwrap().status.label(), theme.text_soft),
        _ if editor.editing.is_some() && !editor.has_saved_key && editor.is_local => ("Local", theme.text_faint),
        _ if editor.editing.is_some() && !editor.has_saved_key => ("No key", theme.warning),
        Some(_) => ("Key saved", theme.text_faint),
        None => ("Not saved yet", theme.text_faint),
    };
    let count = editor.model_count;
    div()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(div().typography(Type::Small).text_color(ink).child(state))
        .child(div().typography(Type::Small).text_color(theme.text_faint).child("·"))
        .child(
            div()
                .typography(Type::Small)
                .text_color(if count == 0 { theme.warning } else { theme.text_faint })
                .child(format!("{count} model{}", if count == 1 { "" } else { "s" })),
        )
}

const ALL_FORMATS: [WireFormat; 5] = [
    WireFormat::OpenaiChat,
    WireFormat::OpenaiResponses,
    WireFormat::AnthropicMessages,
    WireFormat::GoogleGenerativeAi,
    WireFormat::MistralConversations,
];

fn connection_card(editor: &ProviderEditor, _stack_form: bool, theme: &Theme) -> impl IntoElement {
    let formats: Vec<(WireFormat, &'static str)> = ALL_FORMATS.map(|format| (format, format_short(format))).to_vec();
    let formats = segmented("format", &formats, editor.format, |format| Box::new(ChooseFormat { format }), theme);
    let key_hint: SharedString = if editor.key_from_store {
        "The saved key. Change it to replace it.".into()
    } else if editor.has_saved_key && editor.key_has_text {
        "Typing a key replaces the saved one.".into()
    } else if editor.has_saved_key {
        "Leave blank to keep the saved key.".into()
    } else if editor.is_local {
        "Optional for a server on this Mac. Leave blank if it needs no key.".into()
    } else {
        "Stored on this Mac. Sent only to the address above.".into()
    };
    let mut card = card(Some("Connection"), None, Some("Where the API lives, and the key that reaches it"), theme).child(
        div()
            .px(px(18.))
            .pt(px(2.))
            .pb(px(18.))
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(field("Name", None, text_input(editor.name.clone(), "connection-name", theme), theme))
            .child(field("API format", None, formats, theme))
            .child(field(
                "Base URL",
                Some(format_hint(editor.format).into()),
                text_input(editor.address.clone(), "connection-address", theme),
                theme,
            ))
            .child(field("API key", Some(key_hint), key_input(editor, theme), theme)),
    );
    if let Some(id) = editor.editing.clone() {
        card = card.child(
            div()
                .px(px(18.))
                .py(px(12.))
                .border_t_1()
                .border_color(theme.border)
                .flex()
                .items_center()
                .gap(px(12.))
                .child(div().flex_1().typography(Type::Small).text_color(theme.text_faint).child("Deleting removes the connection and its saved API key."))
                .child(Button::new("delete-connection", "Delete connection", Kind::Danger).action(RemoveConnection { id }).tag("delete-connection")),
        );
    }
    card
}

fn cancel_login(reconnect: bool) -> impl IntoElement {
    let retry = Button::new("retry-chatgpt", "Retry", Kind::Secondary);
    div()
        .flex()
        .flex_wrap()
        .gap(px(8.))
        .child(if reconnect {
            retry.action(ReconnectChatGpt)
        } else {
            retry.action(ConnectChatGpt)
        })
        .child(
            Button::new("cancel-chatgpt", "Cancel", Kind::Secondary)
                .action(CancelChatGpt)
                .tag("cancel-chatgpt"),
        )
}

fn chatgpt_card(editor: &ProviderEditor, plan: &wack_core::chatgpt::Config, theme: &Theme) -> impl IntoElement {
    use wack_core::chatgpt::Status;
    let id = editor.editing.clone().unwrap_or_default();
    let status = plan.status;
    let active = status == Status::Connected;
    let confirm = status == Status::Confirm;
    let words = if editor.waiting {
        "Finish signing in through your browser, then return to WackCode."
    } else {
        match status {
            Status::Connected if editor.refreshing_plan => "Fetching the models available on your ChatGPT plan…",
            Status::Connected if editor.models.is_empty() => {
                "No models are available yet. Refresh models to check what your plan offers."
            }
            Status::Connected => "Eligible requests use your ChatGPT plan or credits. Manage your limits in ChatGPT settings.",
            Status::Confirm => {
                "Enable your ChatGPT plan or credits for WackCode, including background tasks. When selected, this connection can run agents, generate titles, step summaries, autocomplete suggestions and writing profiles from earlier messages, and resume chats when tasks finish. You can switch it off at any time."
            }
            Status::Permission => "You’re signed in. Allow plan usage in ChatGPT to use models, or choose a separate API key connection.",
            Status::SignedOut => "Sign in again to use this account. Your chats and model preferences are saved.",
        }
    };
    let connect = if status == Status::Permission {
        "Allow plan usage"
    } else {
        "Sign in again"
    };
    let actions = div()
        .flex()
        .items_center()
        .flex_wrap()
        .gap(px(8.))
        .when(editor.waiting, |row| row.child(cancel_login(true)))
        .when(!editor.waiting, |row| {
            row.when(confirm, |row| {
                row.child(
                    Button::new("enable-plan", "Enable ChatGPT plan", Kind::Primary)
                        .action(EnableChatGpt)
                        .tag("enable-plan"),
                )
            })
            .when(!confirm, |row| {
                row.child(
                    Button::new("sign-in-plan", connect, if active { Kind::Secondary } else { Kind::Primary })
                        .action(ReconnectChatGpt)
                        .enabled(!editor.dirty)
                        .tag("sign-in-plan"),
                )
            })
            .when(active, |row| {
                row.child(
                    Button::new(
                        "refresh-plan",
                        if editor.refreshing_plan {
                            "Refreshing…"
                        } else {
                            "Refresh models"
                        },
                        Kind::Secondary,
                    )
                    .action(RefreshChatGpt)
                    .enabled(!editor.dirty && !editor.refreshing_plan)
                    .tag("refresh-plan"),
                )
            })
            .when(status != Status::SignedOut, |row| {
                row.child(
                    Button::new("sign-out-plan", "Sign out", Kind::Secondary)
                        .action(SignOutChatGpt)
                        .enabled(!editor.dirty)
                        .tag("sign-out-plan"),
                )
            })
        });
    card(
        Some(if confirm { "Use your ChatGPT plan" } else { "ChatGPT account" }),
        None,
        None,
        theme,
    )
    .child(
        div()
            .px(px(18.))
            .pb(px(16.))
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(crate::brand::view(crate::brand::Brand::Openai, px(24.), theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .typography(Type::UiStrong)
                            .text_color(theme.text)
                            .child(if plan.email.is_empty() {
                                "ChatGPT".to_string()
                            } else {
                                plan.email.clone()
                            }),
                    )
                    .child(
                        Button::new("manage-plan", "Manage usage", Kind::Secondary)
                            .action(ChatGptUsage)
                            .tag("manage-plan"),
                    ),
            )
            .child(div().typography(Type::Ui).text_color(theme.text_dim).child(words))
            .child(actions)
            .when(active && !editor.models.is_empty(), |row| {
                row.child(field(
                    "Name",
                    None,
                    text_input(editor.name.clone(), "connection-name", theme),
                    theme,
                ))
            }),
    )
    .child(
        div()
            .px(px(18.))
            .py(px(12.))
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .typography(Type::Small)
                    .text_color(theme.text_dim)
                    .child("Removing this account keeps its chats on your Mac."),
            )
            .child(
                Button::new("delete-connection", "Remove connection", Kind::Danger)
                    .action(RemoveConnection { id })
                    .tag("delete-connection"),
            ),
    )
}

fn models_card(editor: &ProviderEditor, theme: &Theme) -> impl IntoElement {
    let count = editor.model_count;
    let badge: SharedString = format!("{count} model{}", if count == 1 { "" } else { "s" }).into();
    let plan = editor.plan.is_some();
    let note = if plan { "Listed by ChatGPT. Expand a model to adjust its settings." } else { "Type an id to fill it from the model catalogue" };
    let mut card = card(Some("Models"), Some(badge), Some(note), theme);
    if editor.models.is_empty() {
        card = card.child(div().px(px(18.)).pt(px(2.)).pb(px(14.)).typography(Type::Ui).text_color(theme.text_dim).child("No models yet. Add at least one below."));
    } else {
        for (index, row) in editor.models.iter().enumerate() {
            let suggest = editor.suggest.as_ref().filter(|suggest| suggest.row == index);
            card = card.child(model_row(index, row, editor.format, suggest, plan, theme));
        }
    }
    if plan { return card; }
    let fetching = !matches!(editor.fetch, FetchView::Idle);
    card.children(fetch_picker(&editor.fetch, theme)).child(
        div()
            .px(px(18.))
            .py(px(12.))
            .border_t_1()
            .border_color(theme.border)
            .flex()
            .gap(px(8.))
            .child(pill("add-model", "Add model", Some(Icon::Plus), false, theme).cursor_pointer().on_click(dispatch(AddModelRow)).tag("add-model"))
            .when(!fetching, |foot| {
                foot.child(
                    pill("fetch-models", "Fetch models", Some(Icon::Download), false, theme)
                        .tooltip(crate::tooltip::tip("Ask this address which models it has"))
                        .cursor_pointer().on_click(dispatch(FetchModelsAction))
                        .tag("fetch-models"),
                )
            }),
    )
}

/// The widths of a model's context and max output fields: room for seven digits beside the
/// faint unit word.
const CONTEXT_WIDTH: f32 = 140.;
const OUTPUT_WIDTH: f32 = 124.;

fn model_row(index: usize, row: &ModelField, connection_format: WireFormat, suggest: Option<&SuggestView>, plan: bool, theme: &Theme) -> impl IntoElement {
    let ModelSummary { id, name, context, output } = row.summary.clone().unwrap_or_default();
    let limits: SharedString = match (context.is_empty(), output.is_empty()) {
        (false, false) => format!("{context} context · {output} out").into(),
        (false, true) => format!("{context} context").into(),
        (true, false) => format!("{output} out").into(),
        (true, true) => SharedString::default(),
    };
    let badge = |word: &'static str| {
        div().flex_none().h(px(18.)).px(px(7.)).rounded_full().flex().items_center().bg(theme.hover).typography(Type::Small).text_color(theme.text_soft).child(word)
    };
    let override_format = row.format.filter(|format| *format != connection_format);
    // The model by its name, with the id it is asked for by after it; or the id alone.
    let title = match (name.is_empty(), id.is_empty()) {
        (false, _) => div()
            .min_w_0()
            .flex()
            .items_baseline()
            .gap(px(8.))
            .child(div().flex_none().typography(Type::UiStrong).text_color(theme.text).child(name))
            .child(div().min_w_0().truncate().typography(Type::Mono).text_color(theme.text_faint).child(id)),
        (true, false) => div().min_w_0().truncate().typography(Type::Mono).text_color(theme.text).child(id),
        (true, true) => div().min_w_0().truncate().typography(Type::Ui).text_color(theme.text_dim).child("New model"),
    };
    // The folded line, as version 2's: a chevron, the model, its context and what it can do.
    let head = div()
        .id(("model-row", index))
        .flex()
        .items_center()
        .gap(px(9.))
        .cursor_pointer()
        .on_click(dispatch(ToggleModelRow { index }))
        .child(
            Icon::ChevronRight
                .view(px(12.), theme.text_dim)
                .with_transformation(gpui::Transformation::rotate(gpui::radians(if row.open { std::f32::consts::FRAC_PI_2 } else { 0. }))),
        )
        .child(title)
        .child(div().flex_1())
        .when(!limits.is_empty(), |head| head.child(div().flex_none().typography(Type::Small).text_color(theme.text_dim).child(limits)))
        .when_some(override_format, |head, format| head.child(badge(format_short(format))))
        .when(row.reasoning, |head| head.child(badge("Reasoning")))
        .when(row.accepts_images, |head| head.child(badge("Vision")))
        .when(!row.open && !plan, |head| head.child(remove_button(("remove-model-head", index), index, None, theme)));
    div()
        .px(px(18.))
        .py(px(10.))
        .border_t_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(head)
        .when(row.open, |body| {
            body.child(crate::motion::enter(
                gpui::ElementId::NamedInteger("model-row-open".into(), index as u64),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .pl(px(21.))
                    .when(!plan, |body| body.child(model_fields(index, row, suggest, theme)))
                    .child(limits_line(index, row, plan, theme))
                    .when(!plan, |body| body.child(model_format_block(index, row, connection_format, theme)))
                    .children(row.reasoning.then(|| efforts_block(index, row, theme)))
                    .children(row.filled.as_ref().filter(|filled| row.summary.as_ref().is_some_and(|summary| summary.id == filled.id)).map(|filled| filled_note(filled, theme))),
            ))
        })
}

/// Optional per-model wire-format override for multi-API gateways (e.g. a Gemini or Claude model on
/// an OpenAI-compatible connection). `Same` inherits the connection's format; the other four pills
/// switch only this model.
fn model_format_block(index: usize, row: &ModelField, connection_format: WireFormat, theme: &Theme) -> impl IntoElement {
    let chosen = row.format.filter(|format| *format != connection_format);
    let mut choices: Vec<(Option<WireFormat>, &'static str)> = Vec::with_capacity(ALL_FORMATS.len());
    choices.push((None, "Same"));
    for format in ALL_FORMATS {
        if format != connection_format {
            choices.push((Some(format), format_short(format)));
        }
    }
    let summary: SharedString = match chosen {
        None => format!("{} (connection default)", format_name(connection_format)).into(),
        Some(format) => format!("{} (overrides connection)", format_name(format)).into(),
    };
    let track = div()
        .flex_none()
        .p(px(3.))
        .rounded_full()
        .bg(theme.hover)
        .flex()
        .gap(px(2.))
        .children(choices.into_iter().enumerate().map(|(choice_index, (value, label))| {
            let on = value == chosen;
            div()
                .id(SharedString::from(format!("model-format-{index}-{choice_index}")))
                .h(px(26.))
                .px(px(11.))
                .rounded_full()
                .flex()
                .items_center()
                .cursor_pointer()
                .typography(if on { Type::UiStrong } else { Type::Ui })
                .text_color(if on { theme.text } else { theme.text_dim })
                .when(on, |choice| choice.bg(theme.raised).border_1().border_color(theme.border).shadow_sm())
                .when(!on, |choice| choice.hover(|choice| choice.text_color(theme.text)))
                .on_click(dispatch(SetModelFormat { index, format: value }))
                .child(label)
        }));
    div()
        .flex()
        .flex_col()
        .items_start()
        .gap(px(7.))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.))
                .child(div().typography(Type::Ui).text_color(theme.text_soft).child("API format"))
                .child(div().typography(Type::Small).text_color(theme.text_faint).child(summary)),
        )
        .child(track)
}

/// The bin that removes a model row.
fn remove_button(id: (&'static str, usize), index: usize, tag: Option<&'static str>, theme: &Theme) -> impl IntoElement {
    let button = div()
        .id(id)
        .flex_none()
        .size(px(26.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .hover(|button| button.bg(theme.hover))
        .tooltip(crate::tooltip::tip("Remove this model"))
        .cursor_pointer().on_click(move |_, window, cx| {
            cx.stop_propagation();
            window.dispatch_action(Box::new(RemoveModelRow { index }), cx);
        })
        .child(Icon::Trash.view(px(14.), theme.text_dim));
    match tag {
        Some(tag) => button.tag(tag).into_any_element(),
        None => button.into_any_element(),
    }
}

/// Tags for the automation socket, which takes only fixed names.
const VISION_TAGS: [&str; 4] = ["model-vision-0", "model-vision-1", "model-vision-2", "model-vision-3"];

/// A labelled switch on a model row.
fn model_switch(id: (&'static str, usize), on: bool, label: &'static str, tip: &'static str, action: impl gpui::Action, tag: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .tooltip(crate::tooltip::tip(tip))
        .on_click(dispatch(action))
        .child(switch(on, theme))
        .child(div().typography(Type::Ui).text_color(if on { theme.text } else { theme.text_dim }).child(label))
        .tag(tag)
}

/// Tags for the automation socket, which takes only fixed names.
const REASONING_TAGS: [&str; 4] = ["model-reasoning-0", "model-reasoning-1", "model-reasoning-2", "model-reasoning-3"];

/// The model's limits, then its Vision and Reasoning switches. Vision off and the model is
/// never sent pictures (screenshots, image files, the user's attachments), and is told they were
/// left out.
fn limits_line(index: usize, row: &ModelField, plan: bool, theme: &Theme) -> impl IntoElement {
    let rule = || div().flex_none().h(px(16.)).w(px(1.)).bg(theme.border);
    div()
        .flex()
        .items_center()
        .gap(px(14.))
        .child(div().w(px(CONTEXT_WIDTH)).flex_none().child(tokens_input(
            row.context.clone(),
            "context",
            "The model's context window in tokens. It decides when chats compact.",
            MODEL_CONTEXT_TAGS.get(index).copied().unwrap_or("model-context"),
            theme,
        )))
        .when(!plan, |line| line.child(div().w(px(OUTPUT_WIDTH)).flex_none().ml(px(-4.)).child(tokens_input(
            row.output.clone(),
            "out",
            "The most the model writes in one reply. Requests never ask for more.",
            MODEL_OUTPUT_TAGS.get(index).copied().unwrap_or("model-output"),
            theme,
        ))))
        .child(rule())
        .child(model_switch(
            ("model-vision", index),
            row.accepts_images,
            "Vision",
            "Whether this model is sent pictures: screenshots, image files and your attachments",
            ToggleModelVision { index },
            VISION_TAGS.get(index).copied().unwrap_or("model-vision"),
            theme,
        ))
        .child(rule())
        .child(model_switch(
            ("model-reasoning", index),
            row.reasoning,
            "Reasoning",
            "Whether this model thinks before it answers, at the efforts ticked below",
            ToggleModelReasoning { index },
            REASONING_TAGS.get(index).copied().unwrap_or("model-reasoning"),
            theme,
        ))
}

/// While Reasoning is on: the efforts the endpoint accepts, as ticks. A ticked effort is filled
/// in the accent with a check; an unticked one is an empty outline with an empty ring, so the two
/// never read alike in any theme.
fn efforts_block(index: usize, row: &ModelField, theme: &Theme) -> impl IntoElement {
    let chips = div().flex().flex_wrap().items_center().gap(px(6.)).children(Reasoning::LEVELS.iter().map(|&effort| {
        let on = row.efforts.contains(&effort);
        let mark = if on {
            Icon::Check.view(px(11.), theme.on_accent).into_any_element()
        } else {
            div().size(px(9.)).rounded_full().border_1().border_color(theme.text_faint).into_any_element()
        };
        div()
            .id(SharedString::from(format!("effort-{index}-{}", effort.label())))
            .h(px(26.))
            .pl(px(8.))
            .pr(px(11.))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(6.))
            .cursor_pointer()
            .typography(Type::Small)
            .when(on, |chip| chip.bg(theme.accent).text_color(theme.on_accent).hover(|chip| chip.bg(theme.accent_hover)))
            .when(!on, |chip| chip.border_1().border_color(theme.border).text_color(theme.text_dim).hover(|chip| chip.bg(theme.hover).text_color(theme.text_soft)))
            .on_click(dispatch(ToggleModelEffort { index, effort }))
            .child(div().size(px(12.)).flex().items_center().justify_center().child(mark))
            .child(effort.label().to_lowercase())
    }));
    let only_off = row.efforts.iter().all(|effort| *effort == Reasoning::Off);
    let ticked = row.efforts.iter().filter(|effort| **effort != Reasoning::Off).count();
    let count: SharedString = match ticked {
        0 => "none ticked".into(),
        1 => "1 effort".into(),
        many => format!("{many} efforts").into(),
    };
    div()
        .flex()
        .flex_col()
        .gap(px(7.))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.))
                .child(div().typography(Type::Ui).text_color(theme.text_soft).child("Efforts it accepts"))
                .child(div().typography(Type::Small).text_color(theme.text_faint).child(count)),
        )
        .child(chips)
        .child(div().typography(Type::Small).text_color(if only_off { theme.warning } else { theme.text_faint }).child(if only_off {
            "Only off is ticked. Tick the efforts this endpoint accepts."
        } else {
            "The ticked efforts are the ones the composer offers for this model. Ticking off lets you turn reasoning off there."
        }))
}

fn model_fields(index: usize, row: &ModelField, suggest: Option<&SuggestView>, theme: &Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        // The catalogue's suggestions hang under the id field while it is typed in.
        .child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .child(text_input(row.id.clone(), MODEL_ID_TAGS.get(index).copied().unwrap_or("model-id"), theme))
                .children(suggest.map(|suggest| suggest_card(suggest, theme))),
        )
        .child(
            div()
                .id(("model-name", index))
                .w(px(NAME_WIDTH))
                .flex_none()
                .tooltip(crate::tooltip::tip("What the app calls this model, such as GLM 5.3. Requests still use the id."))
                .child(text_input(row.name.clone(), MODEL_NAME_TAGS.get(index).copied().unwrap_or("model-name"), theme)),
        )
        .child(remove_button(("remove-model", index), index, Some(REMOVE_MODEL_TAGS.get(index).copied().unwrap_or("remove-model")), theme))
}

/// The display name field's width.
const NAME_WIDTH: f32 = 220.;

/// A labelled control in the connection card.
pub(crate) fn field(label: &'static str, hint: Option<SharedString>, control: impl IntoElement, theme: &Theme) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .items_start()
        .gap(px(7.))
        .child(div().typography(Type::Ui).text_color(theme.text_soft).child(label))
        .child(control)
        .when_some(hint, |block, hint| block.child(div().typography(Type::Small).text_color(theme.text_faint).child(hint)))
}

/// A field's ground, as round as the app's other controls but wide enough for an address.
pub(crate) fn text_input(field: Entity<TextField>, tag: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .w_full()
        .h(px(34.))
        .px(px(11.))
        .rounded(px(9.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .child(field)
        .tag(tag)
}

/// A token count's field: [`text_input`]'s ground with its unit written faintly at the end, so
/// two numbers side by side can't be mistaken for each other.
fn tokens_input(field: Entity<TextField>, unit: &'static str, tip: &'static str, tag: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .id(tag)
        .w_full()
        .h(px(34.))
        .pl(px(11.))
        .pr(px(10.))
        .rounded(px(9.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .gap(px(6.))
        .tooltip(crate::tooltip::tip(tip))
        .child(div().flex_1().min_w_0().child(field))
        .child(div().flex_none().typography(Type::Small).text_color(theme.text_faint).child(unit))
        .tag(tag)
}

/// The key's field: its ground, and the eye that shows or hides what it holds. The eye is there
/// only when there is something to look at, as version 2 had it.
fn key_input(editor: &ProviderEditor, theme: &Theme) -> impl IntoElement {
    let eye = editor.key_present.then(|| {
        let (icon, tip) = if editor.key_revealed {
            (Icon::EyeOff, "Hide the API key")
        } else if editor.has_saved_key && !editor.key_has_text {
            (Icon::Eye, "Show the saved API key")
        } else {
            (Icon::Eye, "Show the API key")
        };
        div()
            .id("reveal-key")
            .flex_none()
            .size(px(24.))
            .rounded_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|button| button.bg(theme.hover))
            .tooltip(crate::tooltip::tip(tip))
            .on_click(dispatch(ToggleConnectionKey))
            .child(icon.view(px(14.), if editor.key_revealed { theme.text_soft } else { theme.text_dim }))
            .tag("reveal-key")
    });
    div()
        .w_full()
        .h(px(34.))
        .pl(px(11.))
        .pr(px(5.))
        .rounded(px(9.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .child(div().flex_1().min_w_0().child(editor.key.clone()))
        .children(eye)
        .tag("connection-key")
}

/// A tall field's ground (a description, a prompt): the whole box takes a click, not only the
/// lines already written.
pub(crate) fn text_area(field: Entity<TextField>, min_height: f32, theme: &Theme) -> gpui::Div {
    let target = field.clone();
    div()
        .w_full()
        .min_h(px(min_height))
        .px(px(11.))
        .py(px(9.))
        .rounded(px(9.))
        .bg(theme.window)
        .border_1()
        .border_color(theme.border)
        .cursor_text()
        .on_mouse_down(gpui::MouseButton::Left, move |_, window, cx| {
            // The shell's root would take focus back as the click bubbles up.
            cx.stop_propagation();
            let handle = gpui::Focusable::focus_handle(target.read(cx), cx);
            window.focus(&handle, cx);
        })
        .child(field)
}

/// The bar under the page while there is something to save, or a word about the last save.
fn save_bar(editor: &ProviderEditor, narrow: bool, theme: &Theme) -> Option<AnyElement> {
    if !editor.dirty && editor.error.is_none() && editor.notice.is_none() {
        return None;
    }
    let status: AnyElement = if let Some(error) = &editor.error {
        div().typography(Type::Ui).text_color(theme.danger).child(error.clone()).into_any_element()
    } else if let Some(notice) = &editor.notice {
        div().typography(Type::Ui).text_color(theme.success).child(notice.clone()).into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .gap(px(7.))
            .child(div().size(px(6.)).rounded_full().bg(theme.accent_text))
            .child(
                div()
                    .typography(Type::Small)
                    .text_color(theme.text_dim)
                    .child(if editor.editing.is_some() { "Unsaved changes" } else { "Not saved yet" }),
            )
            .into_any_element()
    };
    let buttons = editor.dirty.then(|| {
        let (cancel, cancel_tag) = if editor.editing.is_some() {
            (Button::new("discard-connection", "Discard", Kind::Secondary).action(DiscardConnection), "discard-connection")
        } else {
            (Button::new("cancel-connection", "Cancel", Kind::Secondary).action(CloseConnectionForm), "cancel-connection")
        };
        let primary = if editor.editing.is_some() { "Save connection" } else { "Create connection" };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(cancel.tag(cancel_tag))
            .child(
                Button::new("save-connection", primary, Kind::Primary)
                    .action(SaveConnection)
                    .enabled(editor.complete)
                    .tag("save-connection"),
            )
    });
    Some(
        div()
            .flex_none()
            .w_full()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .child(
                div()
                    .w_full()
                    .px(px(if narrow { 24. } else { 48. }))
                    .py(px(12.))
                    .flex()
                    .justify_center()
                    .child(
                        div()
                            .w_full()
                            .max_w(px(PAGE_WIDTH))
                            .flex()
                            .items_center()
                            .gap(px(12.))
                            .child(div().flex_1().min_w_0().child(status))
                            .children(buttons),
                    ),
            )
            .into_any_element(),
    )
}

/// A round monogram: the name's first letter.
fn monogram(name: &str, on: bool, large: bool, theme: &Theme) -> impl IntoElement {
    let letter: String = name.chars().find(|c| c.is_alphanumeric()).map(|c| c.to_uppercase().collect()).unwrap_or_default();
    div()
        .flex_none()
        .size(px(if large { 42. } else { 30. }))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(if on { theme.accent_wash } else { theme.hover })
        .typography(if large { Type::Title } else { Type::UiStrong })
        .text_color(if on { theme.accent_text } else { theme.text_faint })
        .child(letter)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_token_counts() {
        assert_eq!(parse_tokens("200000"), Some(200_000));
        assert_eq!(parse_tokens("200k"), Some(200_000));
        assert_eq!(parse_tokens("1M"), Some(1_000_000));
        assert_eq!(parse_tokens("1.5m"), Some(1_500_000));
        assert_eq!(parse_tokens("128_000"), Some(128_000));
        assert_eq!(parse_tokens("lots"), None);
        assert_eq!(parse_tokens("0"), None);
        assert_eq!(parse_tokens(""), None);
    }

    #[test]
    fn token_counts_read_back_exactly() {
        for tokens in [128_000, 200_000, 1_000_000, 1_048_576, 999, 64_000, 204_800, 1_500_000, 131_072, 1_050_000, 393_216] {
            assert_eq!(parse_tokens(&tokens_text(tokens)), Some(tokens), "{tokens}");
        }
        assert_eq!(tokens_text(1_000_000), "1M");
        assert_eq!(tokens_text(1_500_000), "1.5M");
        assert_eq!(tokens_text(128_000), "128k");
        assert_eq!(tokens_text(204_800), "204.8k");
        assert_eq!(tokens_text(131_072), "131072");
    }

    #[test]
    fn facts_round_counts_for_reading() {
        assert_eq!(tokens_about(1_048_576), "1.05M");
        assert_eq!(tokens_about(1_000_000), "1M");
        assert_eq!(tokens_about(393_216), "393.2k");
        assert_eq!(tokens_about(128_000), "128k");
        assert_eq!(tokens_about(512), "512");
    }

    #[test]
    fn a_saved_key_shown_for_a_look_is_not_a_typed_one() {
        assert_eq!(key_change("sk-typed", None), Some("sk-typed"));
        assert_eq!(key_change("", None), None);
        assert_eq!(key_change("", Some("sk-saved")), None);
        assert_eq!(key_change("sk-saved", Some("sk-saved")), None);
        assert_eq!(key_change("sk-replacement", Some("sk-saved")), Some("sk-replacement"));
    }

    #[test]
    fn a_host_is_the_address_without_its_scheme_or_path() {
        assert_eq!(host_of("https://openrouter.ai/api/v1"), "openrouter.ai");
        assert_eq!(host_of("http://localhost:1234/v1"), "localhost:1234");
        assert_eq!(host_of("api.example.com/v1"), "api.example.com");
        assert_eq!(host_of(" https://api.anthropic.com "), "api.anthropic.com");
    }
}
