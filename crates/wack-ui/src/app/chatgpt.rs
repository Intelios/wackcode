//! A single cancellable browser handoff. Account records and rotating credentials
//! stay in the engine. Leaving an editor cannot apply a callback to a different one.

use super::*;
use wack_core::chatgpt::Status;

impl AppState {
    pub fn cancel_chatgpt(&mut self, cx: &mut Context<Self>) {
        self.chatgpt_login = None;
        self.form.waiting = false;
        cx.notify();
    }

    pub fn sign_in_chatgpt(&mut self, reconnect: bool, cx: &mut Context<Self>) {
        self.cancel_chatgpt(cx);
        self.open_settings_section(Section::Providers, cx);
        if !reconnect {
            self.close_connection_form(cx);
        }
        let id = self.form.editing.as_deref();
        if reconnect && id.is_none() {
            return;
        }
        self.form.error = None;
        let login = match self.store.chatgpt_login(id) {
            Ok(login) => login,
            Err(error) => {
                self.form.error = Some(error.into());
                cx.notify();
                return;
            }
        };
        self.form.waiting = true;
        cx.open_url(login.browser_url());
        let work = Tokio::spawn(cx, login.finish());
        self.chatgpt_login = Some(cx.spawn(async move |app, cx| {
            let result = work.await.unwrap_or_else(|_| Err("ChatGPT sign-in stopped. Try again.".into()));
            let _ = app.update(cx, |app, cx| {
                app.form.waiting = false;
                match result.and_then(|verified| app.store.save_chatgpt(verified)) {
                    Ok(connection) => {
                        let connected = connection.chatgpt.as_ref().is_some_and(|c| c.status == Status::Connected);
                        app.form.edit(&connection, cx);
                        app.watch_form(cx);
                        if connected {
                            app.refresh_chatgpt(&connection.id, cx);
                        }
                    }
                    Err(message) => app.form.error = Some(message.into()),
                }
                app.sync_suggestion_views(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub fn enable_chatgpt(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.form.editing.clone() else {
            return;
        };
        match self.store.confirm_chatgpt(&id) {
            Ok(()) => self.refresh_chatgpt(&id, cx),
            Err(e) => self.form.error = Some(e.into()),
        }
        cx.notify();
    }

    pub fn refresh_chatgpt(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.store.connection(id).is_some_and(|c| c.chatgpt.is_some()) || self.chatgpt_refresh.contains(id) {
            return;
        }
        let account = match self.store.chatgpt_handle(id) {
            Ok(a) => a,
            Err(e) => {
                self.form.error = Some(e.into());
                cx.notify();
                return;
            }
        };
        let id = id.to_string();
        self.chatgpt_refresh.insert(id.clone());
        if self.form.editing.as_deref() == Some(&id) {
            self.form.error = None;
            self.form.refreshing_plan = true;
        }
        let work = Tokio::spawn(cx, account.models());
        cx.spawn(async move |app, cx| {
            let result = work.await.unwrap_or_else(|_| Err("Fetching ChatGPT models stopped.".to_string()));
            let _ = app.update(cx, |app, cx| {
                app.chatgpt_refresh.remove(&id);
                let editing = app.form.editing.as_ref() == Some(&id);
                let dirty = editing && app.form.dirty(cx, app.store.connection(&id));
                if editing {
                    app.form.refreshing_plan = false;
                }
                if dirty {
                    app.form.error = Some("Save or discard your changes before refreshing models.".into());
                    cx.notify();
                    return;
                }
                let result = result.and_then(|models| app.store.save_chatgpt_models(&id, models));
                if result.is_err() {
                    let _ = app.store.reload_chatgpt();
                }
                if editing && let Some(c) = app.store.connection(&id) {
                    app.form.edit(c, cx);
                    app.form.error = result.err().map(Into::into);
                    app.watch_form(cx);
                } else if let Err(error) = result
                    && app.store.connection(&id).is_some()
                {
                    app.notice = Some(error.into());
                }
                app.sync_suggestion_views(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub fn disconnect_chatgpt(&mut self, id: &str, remove: bool, cx: &mut Context<Self>) {
        self.cancel_chatgpt(cx);
        match self.store.disconnect_chatgpt(id, remove) {
            Ok(revoke) => {
                if remove {
                    self.close_connection_form(cx);
                } else {
                    self.edit_connection(id, cx);
                }
                self.sync_suggestion_views(cx);
                let work = Tokio::spawn(cx, revoke.finish());
                cx.spawn(async move |app, cx| {
                    let result = work
                        .await
                        .unwrap_or_else(|_| Err("Signed out locally. Check access in ChatGPT settings.".into()));
                    if let Err(message) = result {
                        let _ = app.update(cx, |app, cx| {
                            app.form.error = Some(message.into());
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
            Err(error) => self.form.error = Some(error.into()),
        }
        cx.notify();
    }
}
