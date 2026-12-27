//! Moving a new chat to another project: the picker's state, and every way into it.
//!
//! The New Chat screen's project name is its own picker (`project_picker.rs` draws and orders it).
//! ⌘P opens it from anywhere in Code: from a chat it brings up the new chat first, and ⎋ gives the
//! chat back. It opens on the project last left, so ⌘P ↩ goes back and forth between two. Pressed
//! again with ⌘ still down it steps along, and letting go of ⌘ then picks, as ⌘Tab does; one
//! press alone waits for typing. ⌘1–9 skip the picker altogether.
//!
//! While ⌘ is held on the New Chat screen the names show their numbers, after a beat, so ⌘C and
//! the like never flash them.

use std::{cell::Cell, collections::HashSet, time::Duration};

use gpui::{Context, Entity, Focusable, ScrollHandle, SharedString, Subscription, Task, Window, prelude::*};
use wack_core::ChatKind;

use super::{AppState, Selection, shown_path};
use crate::{
    project_picker::{self, Found, NameField, Place, ProjectLine, Walk, Word, few, found, shelved},
    text_field::{TextField, TextFieldEvent},
    typography::Type,
};

/// How long ⌘ is held before the names show their numbers.
const NUMBERS_AFTER: Duration = Duration::from_millis(140);

/// The picker while it is open.
pub struct Switching {
    /// What the letters are typed into, laid unseen over the big name.
    pub field: Entity<TextField>,
    walk: Walk,
    scroll: ScrollHandle,
    /// The chat ⌘P left for the New Chat screen: ⎋ goes back to it.
    back: Option<String>,
    _subscriptions: Vec<Subscription>,
}

/// What ⌘ being held shows, and the projects last on screen.
#[derive(Default)]
pub struct Switched {
    numbers: bool,
    waiting: Option<Task<()>>,
    /// Newest first, since launch.
    visited: Vec<String>,
    /// How many names the line had room for when last drawn: stepping past them unfolds the rest.
    shown: Cell<usize>,
}

impl AppState {
    fn places(&self) -> Vec<Place> {
        self.store
            .projects()
            .iter()
            .map(|project| Place {
                id: project.id.clone(),
                name: project.name.clone(),
                pinned: project.pinned,
                used: self.store.chats(&project.id).first().map_or(0, |chat| chat.updated),
            })
            .collect()
    }

    /// The project the new chat on screen is in; `None` with no project, or off that screen.
    fn new_chat_project(&self) -> Option<&str> {
        match &self.selection {
            Selection::NewChat(project) => Some(project),
            _ => None,
        }
    }

    fn on_code_new_chat(&self) -> bool {
        matches!(self.selection, Selection::NewChat(_) | Selection::NewChatNoProject)
    }

    /// Notes the project now on screen, so ⌘P can offer the one before it.
    pub(super) fn note_visit(&mut self) {
        if let Some(id) = self.current_project().map(|project| project.id.clone()) {
            self.switched.visited.retain(|visited| *visited != id);
            self.switched.visited.insert(0, id);
        }
    }

    /// The project last on screen before this one, or else the most recently used other one.
    fn previous_project(&self) -> Option<String> {
        let here = self.new_chat_project();
        let places = self.places();
        let there = |id: &str| Some(id) != here && places.iter().any(|place| place.id == id);
        self.switched
            .visited
            .iter()
            .find(|id| there(id))
            .cloned()
            .or_else(|| places.iter().filter(|place| there(&place.id)).max_by_key(|place| place.used).map(|place| place.id.clone()))
    }

    /// What the typed letters find, best first, and whether anything is typed.
    fn finds(&self, cx: &gpui::App) -> (Vec<Found>, bool) {
        let typed = self.switching.as_ref().map(|switching| switching.field.read(cx).text().to_string()).unwrap_or_default();
        (found(&self.places(), &typed, self.new_chat_project()), !typed.trim().is_empty())
    }

    /// The big name clicked: the picker opens on the project it names, or closes.
    pub fn toggle_project_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switching.is_some() {
            self.close_project_picker(cx);
        } else {
            self.open_project_picker(false, window, cx);
        }
    }

    /// ⌘P: opens the picker on the project last left, or steps along while it is open.
    pub fn switch_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switching.is_none() {
            self.open_project_picker(true, window, cx);
        } else {
            self.step_project(1, cx);
        }
        if let Some(switching) = &mut self.switching {
            switching.walk.taps += 1;
        }
    }

    fn open_project_picker(&mut self, by_key: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.selection == Selection::Settings {
            self.close_settings(cx);
        }
        let back = match &self.selection {
            Selection::Chat(chat) if self.area() == ChatKind::Code => Some(chat.clone()),
            Selection::NewChat(_) | Selection::NewChatNoProject => None,
            _ => return,
        };
        if back.is_some() {
            let project = self.current_project().map(|project| project.id.clone());
            self.select(project.map_or(Selection::NewChatNoProject, Selection::NewChat), cx);
        }
        self.menu = None;
        self.command_editor = None;
        self.close_slash(cx);
        let field = cx.new(|cx| TextField::new(Type::Ui, "", cx));
        let focus = field.read(cx).focus_handle(cx);
        let subscriptions = vec![
            cx.subscribe(&field, |app, _, event: &TextFieldEvent, cx| {
                if *event == TextFieldEvent::Changed {
                    app.project_typed(cx);
                }
            }),
            // Focus gone elsewhere closes it; the window losing the front does not.
            cx.on_blur(&focus, window, |app, window, cx| {
                if window.is_window_active() {
                    app.close_project_picker(cx);
                }
            }),
        ];
        let here = self.new_chat_project().map(str::to_string);
        let at = if by_key { self.previous_project().or(here) } else { here.or_else(|| shelved(&self.places()).first().map(|place| place.id.clone())) };
        self.switching = Some(Switching { field, walk: Walk { at, ..Default::default() }, scroll: ScrollHandle::new(), back, _subscriptions: subscriptions });
        self.look_up_aimed_branch(cx);
        cx.notify();
    }

    /// ⎋, or a click away: the new chat stays where it was, and the chat ⌘P left comes back.
    pub fn close_project_picker(&mut self, cx: &mut Context<Self>) {
        let Some(switching) = self.switching.take() else {
            return;
        };
        if let Some(chat) = switching.back.filter(|chat| self.store.chat(chat).is_some()) {
            self.select(Selection::Chat(chat), cx);
        }
        cx.notify();
    }

    fn project_typed(&mut self, cx: &mut Context<Self>) {
        let (list, _) = self.finds(cx);
        let Some(switching) = &mut self.switching else {
            return;
        };
        switching.walk.at = list.first().map(|found| found.id.clone());
        switching.walk.all = false;
        self.look_up_aimed_branch(cx);
        cx.notify();
    }

    pub fn step_project(&mut self, by: isize, cx: &mut Context<Self>) {
        let (list, typed) = self.finds(cx);
        let here = self.new_chat_project().map(str::to_string);
        let shown = self.switched.shown.get();
        let Some(switching) = &mut self.switching else {
            return;
        };
        switching.walk.step(by, &list, shown, typed, here.as_deref());
        self.reveal_aimed(&list, cx);
    }

    /// Up or down a row of the unfolded names, to whichever sits nearest; ↓ unfolds them first.
    pub fn climb_projects(&mut self, by: isize, cx: &mut Context<Self>) {
        let (list, _) = self.finds(cx);
        let Some(switching) = &mut self.switching else {
            return;
        };
        if !switching.walk.all {
            if by > 0 {
                self.unfold_projects_here(cx);
            }
            return;
        }
        let words: Vec<_> = (0..list.len()).filter_map(|index| Some((index, switching.scroll.bounds_for_item(index)?))).collect();
        let at = list.iter().position(|found| Some(&found.id) == switching.walk.at.as_ref());
        let Some(from) = words.iter().find(|(index, _)| Some(*index) == at).map(|(_, bounds)| *bounds) else {
            return;
        };
        let off = |bounds: &gpui::Bounds<gpui::Pixels>| f32::from(bounds.center().x - from.center().x).abs();
        let past = |bounds: &gpui::Bounds<gpui::Pixels>| f32::from(bounds.top() - from.top()) * by as f32;
        // The nearest row that way, then the nearest name in it.
        let row = words.iter().map(|(_, bounds)| past(bounds)).filter(|past| *past > 1.).min_by(f32::total_cmp);
        let next = row.and_then(|row| words.iter().filter(|(_, bounds)| (past(bounds) - row).abs() < 1.).min_by(|(_, a), (_, b)| off(a).total_cmp(&off(b))));
        if let Some((index, _)) = next {
            switching.walk.at = Some(list[*index].id.clone());
            self.reveal_aimed(&list, cx);
        }
    }

    /// "9 more": every name, opening the picker if it is not.
    pub fn unfold_projects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.switching.is_none() {
            self.open_project_picker(false, window, cx);
        }
        self.unfold_projects_here(cx);
    }

    fn unfold_projects_here(&mut self, cx: &mut Context<Self>) {
        if let Some(switching) = &mut self.switching {
            switching.walk.all = true;
            cx.notify();
        }
    }

    fn reveal_aimed(&mut self, list: &[Found], cx: &mut Context<Self>) {
        if let Some(switching) = &self.switching
            && switching.walk.all
            && let Some(at) = list.iter().position(|found| Some(&found.id) == switching.walk.at.as_ref())
        {
            switching.scroll.scroll_to_item(at);
        }
        self.look_up_aimed_branch(cx);
        cx.notify();
    }

    fn look_up_aimed_branch(&mut self, cx: &mut Context<Self>) {
        if let Some(at) = self.switching.as_ref().and_then(|switching| switching.walk.at.clone()) {
            self.look_up_branch(&at, cx);
        }
    }

    /// ↩: the new chat moves to the project the name shows. Nothing, when nothing fits.
    pub fn pick_aimed_project(&mut self, cx: &mut Context<Self>) {
        if let Some(at) = self.switching.as_ref().and_then(|switching| switching.walk.at.clone()) {
            self.choose_new_chat_project(Some(at), cx);
        }
    }

    /// ⌘1–9: the project with that number, wherever in Code the user is; ⌘0 is No project.
    pub fn pick_project_number(&mut self, number: usize, cx: &mut Context<Self>) {
        if self.area() != ChatKind::Code || self.selection == Selection::Welcome {
            return;
        }
        let project = match number.checked_sub(1) {
            None => None,
            Some(index) => match shelved(&self.places()).get(index) {
                Some(place) => Some(place.id.clone()),
                None => return,
            },
        };
        if self.on_code_new_chat() {
            self.choose_new_chat_project(project, cx);
        } else {
            self.select(project.map_or(Selection::NewChatNoProject, Selection::NewChat), cx);
        }
    }

    /// ⌘ went down or up (`down`), alone or with another modifier (`alone`).
    pub fn command_held(&mut self, down: bool, alone: bool, cx: &mut Context<Self>) {
        if !down {
            let stepped = self.switching.as_mut().is_some_and(|switching| std::mem::take(&mut switching.walk.taps) > 1);
            self.hide_project_numbers(cx);
            if stepped {
                self.pick_aimed_project(cx);
            }
        } else if alone && self.on_code_new_chat() && !self.switched.numbers {
            self.switched.waiting = Some(cx.spawn(async move |app, cx| {
                cx.background_executor().timer(NUMBERS_AFTER).await;
                let _ = app.update(cx, |app, cx| {
                    app.switched.numbers = true;
                    cx.notify();
                });
            }));
        }
    }

    /// Also when the window loses the front: ⌘Tab's own ⌘ comes up in another app.
    pub fn hide_project_numbers(&mut self, cx: &mut Context<Self>) {
        self.switched.waiting = None;
        if std::mem::take(&mut self.switched.numbers) {
            cx.notify();
        }
    }

    /// The New Chat screen's line of names, and its name as a field while the picker is open.
    /// `None` off that screen, or with nowhere else to go.
    pub fn project_line(&self, window: &Window, cx: &gpui::App) -> Option<ProjectLine> {
        if !self.on_code_new_chat() {
            return None;
        }
        let here = self.new_chat_project();
        let places = self.places();
        let shelf = found(&places, "", here);
        let (list, typed) = if self.switching.is_some() { self.finds(cx) } else { (shelf.clone(), false) };
        let aimed = self.switching.as_ref().map_or(here, |switching| switching.walk.at.as_deref());
        let few = |shown: usize| few(&list, shown, &[here.filter(|_| !typed), aimed]);
        let shown = project_picker::shown_in(project_picker::room(), list.len(), few, |name| project_picker::name_width(name, window));
        self.switched.shown.set(shown);
        let line = match &self.switching {
            Some(switching) => switching.walk.line(&list, shown, typed, here),
            None => few(shown),
        };
        if self.switching.is_none() && shelf.iter().all(|found| Some(found.id.as_str()) == here) {
            return None;
        }
        let waiting = self.waiting_projects(cx);
        let words = line
            .iter()
            .map(|found| Word {
                id: found.id.clone().into(),
                name: found.name.clone().into(),
                lit: found.lit.clone(),
                here: Some(found.id.as_str()) == aimed,
                waits: Some(found.id.as_str()) != here && waiting.contains(&found.id),
                number: shelf.iter().position(|place| place.id == found.id).map(|index| index + 1).filter(|number| self.switched.numbers && *number < 10),
                path: self.store.project(&found.id).map(|project| shown_path(&project.path)).unwrap_or_default().into(),
            })
            .collect();
        let field = self.switching.as_ref().map(|switching| {
            let aimed = aimed.and_then(|id| list.iter().find(|found| found.id == id)).and_then(|found| Some((found, self.store.project(&found.id)?)));
            match aimed {
                Some((found, project)) => NameField {
                    input: Some(switching.field.clone()),
                    name: found.name.clone().into(),
                    lit: found.lit.clone(),
                    place: Some((shown_path(&project.path).into(), self.branch(&found.id).map(|branch| SharedString::from(branch.to_string())))),
                },
                None => NameField { input: Some(switching.field.clone()), name: switching.field.read(cx).text().to_string().into(), lit: Vec::new(), place: None },
            }
        });
        Some(ProjectLine {
            words,
            shown,
            more: list.len() - line.len(),
            field,
            scroll: self.switching.as_ref().map(|switching| switching.scroll.clone()).unwrap_or_default(),
        })
    }

    /// The projects with a chat that finished while the user was elsewhere, or waits for an answer.
    fn waiting_projects(&self, cx: &gpui::App) -> HashSet<String> {
        self.sessions
            .iter()
            .filter(|(_, session)| {
                let session = session.read(cx);
                session.unread || session.asking.is_some() || session.computer_card().is_some()
            })
            .filter_map(|(id, _)| self.store.chat(id).filter(|chat| !chat.is_archived())?.project.clone())
            .collect()
    }
}
