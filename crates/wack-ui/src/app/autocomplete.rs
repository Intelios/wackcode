//! The chat's composer owns its transient suggestion. Only a live user turn may request one.
//! Style refreshes run independently for Code and Chat. Before sending a sample and again
//! before caching it, check that the same refresh still owns the area.

use super::*;
use wack_core::autocomplete::{self as helper, Config, Profile, REFRESH_AFTER, Sample};

const AREAS: [ChatKind; 2] = [ChatKind::Code, ChatKind::Chat];

#[derive(Default)]
pub(super) struct Profiles {
    areas: HashMap<ChatKind, Area>,
    serial: u64,
}

#[derive(Default)]
struct Area {
    profile: Option<Profile>,
    refresh: Option<u64>,
    /// New messages since the last refresh started, including while it is running.
    pending: usize,
    attempted: bool,
}

impl Area {
    fn note(&mut self, prompts: usize) -> bool {
        self.pending = self.pending.saturating_add(prompts);
        self.refresh.is_none() && (!self.attempted || self.pending >= REFRESH_AFTER)
    }

    fn start(&mut self, serial: u64) {
        self.refresh = Some(serial);
        self.pending = 0;
        // An unusable response must not resend the entire history on every turn.
        self.attempted = true;
    }
}

impl Profiles {
    pub(super) fn load(store: &Store) -> Self {
        let mut profiles = Self::default();
        if store.autocomplete().profiles_enabled() {
            for kind in AREAS {
                if let Some(profile) = Profile::load(store, kind) {
                    profiles.areas.insert(kind, Area { pending: profile.pending, profile: Some(profile), refresh: None, attempted: true });
                }
            }
        }
        profiles
    }

    fn current(&self, kind: ChatKind, serial: u64) -> bool {
        self.areas.get(&kind).is_some_and(|area| area.refresh == Some(serial))
    }
}

impl AppState {
    pub fn toggle_autocomplete(&mut self, cx: &mut Context<Self>) {
        let mut config = self.store.autocomplete().clone();
        config.helper.enabled = !config.helper.enabled;
        self.set_autocomplete(config, cx);
    }

    pub fn toggle_personalization(&mut self, cx: &mut Context<Self>) {
        let mut config = self.store.autocomplete().clone();
        config.personalize = !config.personalize;
        self.set_autocomplete(config, cx);
    }

    pub fn choose_autocomplete_model(&mut self, connection: String, model: String, cx: &mut Context<Self>) {
        let mut config = self.store.autocomplete().clone();
        config.helper.connection = Some(connection);
        config.helper.model = Some(model);
        self.autocomplete_models_open = false;
        self.set_autocomplete(config, cx);
    }

    fn set_autocomplete(&mut self, config: Config, cx: &mut Context<Self>) {
        cx.notify();
        if *self.store.autocomplete() == config {
            return;
        }
        self.autocomplete_error = None;
        if let Err(error) = self.store.set_autocomplete(config) {
            self.autocomplete_error = Some(error.into());
            return;
        }
        self.clear_completions(cx);
        for kind in AREAS {
            self.clear_profile(kind);
            if self.store.autocomplete().profiles_enabled() {
                self.refresh_profile(kind, cx);
            }
        }
    }

    pub(super) fn clear_completions(&self, cx: &mut Context<Self>) {
        for session in self.sessions.values() {
            let composer = session.read(cx).composer.clone();
            composer.update(cx, TextField::invalidate_suggestion);
        }
    }

    fn clear_profile(&mut self, kind: ChatKind) {
        self.profiles.areas.remove(&kind);
        if let Err(error) = Profile::clear(self.store.data_folder(), kind) {
            self.autocomplete_error = Some(error.into());
        }
    }

    pub(super) fn forget_profile_source(&mut self, chat: &str, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get(chat) {
            let composer = session.read(cx).composer.clone();
            composer.update(cx, TextField::invalidate_suggestion);
        }
        for kind in AREAS {
            if self.profiles.areas.get(&kind).is_some_and(|area| {
                area.profile.as_ref().is_some_and(|p| p.includes(chat))
                    || (area.refresh.is_some() && self.store.chat(chat).is_none_or(|c| c.kind == kind))
            }) {
                self.clear_profile(kind);
                self.clear_completions(cx);
            }
        }
    }

    pub(super) fn after_prompt(&mut self, id: &str, prompts: usize, success: bool, cx: &mut Context<Self>) {
        let config = self.store.autocomplete();
        let Some(chat) = self.store.chat(id).filter(|chat| !chat.is_archived() && config.helper.enabled) else { return };
        let kind = chat.kind;
        if success {
            self.request_completion(chat, cx);
        }
        if config.profiles_enabled() {
            let area = self.profiles.areas.entry(kind).or_default();
            let due = area.note(prompts);
            if let Some(profile) = &mut area.profile {
                profile.pending = area.pending;
                if let Err(error) = profile.save(self.store.data_folder(), kind) {
                    self.autocomplete_error = Some(error.into());
                }
            }
            if due {
                self.refresh_profile(kind, cx);
            }
        }
    }

    fn request_completion(&self, chat: &Chat, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get(&chat.id) else { return };
        let session = session.read(cx);
        let Some(revision) = session.autocomplete_revision(cx) else { return };
        let Some(context) = session.autocomplete_context() else { return };
        let Some(Ok((provider, connection, model))) = self.store.autocomplete_setup() else { return };
        let profile = self.profiles.areas.get(&chat.kind).and_then(|area| area.profile.as_ref());
        let request = context.request(&model, profile);
        let recorder = self.store.chat_recorder(&connection, chat);
        let work = Tokio::spawn(cx, async move {
            let recorder = recorder.as_deref().map(|r| r as &dyn wack_core::Recorder);
            helper::suggest(&provider, &request, recorder).await
        });
        let id = chat.id.clone();
        cx.spawn(async move |app, cx| {
            let Ok(Some(text)) = work.await else { return };
            let _ = app.update(cx, |app, cx| {
                let Some(session) = app.sessions.get(&id) else { return };
                let session = session.read(cx);
                if session.autocomplete_revision(cx) == Some(revision)
                    && app.store.autocomplete().helper.enabled
                    && app.store.connection(&connection.id) == Some(&connection)
                    && app.store.chat(&id).is_some_and(|chat| !chat.is_archived())
                {
                    let composer = session.composer.clone();
                    composer.update(cx, |field, cx| field.suggest(text, cx));
                }
            });
        })
        .detach();
    }

    fn refresh_profile(&mut self, kind: ChatKind, cx: &mut Context<Self>) {
        let paths: Vec<_> = self
            .store
            .all_chats()
            .filter(|chat| chat.kind == kind && !chat.is_archived())
            .map(|chat| (chat.id.clone(), self.store.session_path(chat)))
            .collect();
        if paths.is_empty() {
            return;
        }
        self.profiles.serial += 1;
        let serial = self.profiles.serial;
        self.profiles.areas.entry(kind).or_default().start(serial);
        cx.spawn(async move |app, cx| {
            let sample = cx.background_spawn(async move { sample_history(paths) }).await;
            let request = app
                .update(cx, |app, cx| {
                    if !app.profiles.current(kind, serial) || !app.store.autocomplete().profiles_enabled() {
                        return None;
                    }
                    let owner = app.store.chat(sample.owner()?)?;
                    let (provider, connection, model) = app.store.autocomplete_setup()?.ok()?;
                    let recorder = app.store.chat_recorder(&connection, owner)?;
                    Some(Tokio::spawn(cx, async move {
                        let result = sample.classify(&model, &provider, Some(&*recorder)).await;
                        (connection, result)
                    }))
                })
                .ok()
                .flatten();
            let result = match request {
                Some(task) => task.await.ok(),
                None => None,
            };
            let _ = app.update(cx, |app, cx| {
                if !app.profiles.current(kind, serial) {
                    return;
                }
                let area = app.profiles.areas.get_mut(&kind).unwrap();
                area.refresh = None;
                if let Some((connection, Some(mut profile))) = result
                    && app.store.connection(&connection.id) == Some(&connection)
                {
                    profile.pending = area.pending;
                    if let Err(error) = profile.save(app.store.data_folder(), kind) {
                        app.autocomplete_error = Some(error.into());
                        cx.notify();
                    }
                    area.profile = Some(profile);
                }
                if area.pending >= REFRESH_AFTER {
                    app.refresh_profile(kind, cx);
                }
            });
        })
        .detach();
    }
}

/// Session replay applies rewinds and excludes app notes. Only user text blocks count, even
/// where steering arrived beside tool results. Never use the expanded command template.
fn sample_history(paths: Vec<(String, PathBuf)>) -> Sample {
    let mut sample = Sample::default();
    for (id, path) in paths {
        let Ok(history) = wack_core::history(&path) else { continue };
        for (index, entry) in history.into_iter().enumerate() {
            let wack_core::HistoryEntry::Message { message, at, command, .. } = entry else { continue };
            if message.role != wack_core::Role::User {
                continue;
            }
            let text = message.text();
            let (words, _) = chat_refs::split(&text);
            let (words, started) = crate::suggestions::split(&words);
            if started.is_some() {
                continue;
            }
            let (words, _) = crate::attachments::split(&words);
            let typed = command.map(|c| c.line());
            sample.add(&id, index, at.unwrap_or_default(), typed.as_deref().unwrap_or(words));
        }
    }
    sample
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ten_new_messages_per_area_and_no_overlap_even_on_failure() {
        let mut profiles = Profiles::default();
        let code = profiles.areas.entry(ChatKind::Code).or_default();
        code.start(1);
        assert!(!code.note(2));
        code.refresh = None; // The first request failed.
        assert!(!code.note(7));
        assert!(code.note(1));
        code.start(2);
        assert!(!code.note(10));
        assert_eq!(code.pending, 10);
        assert!(!profiles.current(ChatKind::Code, 1));
        assert!(profiles.current(ChatKind::Code, 2));
        assert!(!profiles.current(ChatKind::Chat, 2));
        let chat = profiles.areas.entry(ChatKind::Chat).or_default();
        assert!(chat.note(1));
        chat.start(3);
        profiles.areas.remove(&ChatKind::Code);
        assert!(!profiles.current(ChatKind::Code, 2));
        assert!(profiles.current(ChatKind::Chat, 3));
    }

    #[test]
    fn sampling_obeys_rewinds_and_ignores_notes_and_assistant_messages() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("sample.jsonl");
        let user = |words, at| {
            serde_json::json!({
                "type": "message", "at": at, "message": wack_core::Message::user(words),
            })
        };
        let mut note = user("hidden instructions", 3);
        note["note"] = "task:1".into();
        let mut answer = user("answer", 4);
        answer["message"]["role"] = "assistant".into();
        let entries = [
            serde_json::json!({"type":"meta","version":1,"cwd":folder.path(),"created":0}),
            user("older", 1),
            note,
            answer,
            user("discarded", 5),
            // The metadata header is not a standing entry. Keep the user, note and answer.
            serde_json::json!({"type":"rewind","keep":3}),
        ];
        let data = entries.iter().map(|e| format!("{e}\n")).collect::<String>();
        std::fs::write(&path, data).unwrap();
        let other = folder.path().join("other.jsonl");
        std::fs::write(&other, format!("{}\n{}\n", entries[0], user("newer", 2))).unwrap();
        let sample = sample_history(vec![("other".into(), other), ("sample".into(), path)]);
        assert_eq!(sample.owner(), Some("other"));
    }
}
