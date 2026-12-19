//! Only Store links ChatGPT registrations to public connections. Reauthorization
//! preserves the existing ID, account, model choices, preferences and chats.
use super::*;
use crate::{Connection, Store, WireFormat};
use wack_llm::HttpProvider;

impl Connection {
    pub fn usable(&self) -> bool {
        self.enabled
            && self
                .chatgpt
                .as_ref()
                .is_none_or(|c| c.status == Status::Connected && !self.models.is_empty())
    }
}

impl Store {
    // Account display information never enters state.json or the usage ledger.
    pub(in crate::store) fn load_chatgpt(&mut self) {
        for connection in &mut self.state.connections {
            if let Some(config) = &mut connection.chatgpt {
                config.display(Account::read(&self.secrets, &connection.id).ok().as_ref());
            }
        }
    }

    pub fn reload_chatgpt(&mut self) -> Result<(), String> {
        self.secrets = SecretStore::load(&self.folder)?;
        self.load_chatgpt();
        Ok(())
    }

    pub fn chatgpt_login(&mut self, id: Option<&str>) -> Result<Login, String> {
        if self.state.chatgpt_host.is_none() {
            self.state.chatgpt_host = Some(format!("urn:uuid:{}", uuid::Uuid::new_v4()));
            self.save()?;
        }
        let prior = if let Some(id) = id {
            self.chatgpt_index(id)?;
            let secrets = SecretStore::load(&self.folder)?;
            let account = Account::read(&secrets, id)
                .map_err(|_| "This registration is missing. Remove the connection and add ChatGPT again.")?;
            Some((id.into(), account))
        } else {
            None
        };
        Login::new(self.state.chatgpt_host.as_deref().unwrap(), prior)
    }

    fn chatgpt_index(&self, id: &str) -> Result<usize, String> {
        self.state
            .connections
            .iter()
            .position(|c| c.id == id && c.chatgpt.is_some())
            .ok_or("This ChatGPT connection no longer exists.".into())
    }

    pub fn save_chatgpt(&mut self, verified: Verified) -> Result<Connection, String> {
        let Verified { prior, account } = verified;
        self.reload_chatgpt()?;
        let mut connection = if let Some(id) = prior.as_deref() {
            let index = self.chatgpt_index(id)?;
            let current = Account::read(&self.secrets, id)?;
            if current.subject != account.subject || current.client_id != account.client_id {
                return Err("Choose the original ChatGPT account or add a new connection.".into());
            }
            self.state.connections[index].clone()
        } else {
            for c in self.connections().iter().filter(|c| c.chatgpt.is_some()) {
                if Account::read(&self.secrets, &c.id).is_ok_and(|a| a.client_id == account.client_id) {
                    return Err(format!("This account is already registered. Sign in again through {}.", c.name));
                }
            }
            let mut name = "ChatGPT".to_string();
            let mut suffix = 2;
            while self.connection(&name).is_some() {
                name = format!("ChatGPT {suffix}");
                suffix += 1;
            }
            Connection {
                id: uuid::Uuid::new_v4().to_string(),
                name,
                format: WireFormat::OpenaiResponses,
                base_url: CHATGPT_API.into(),
                models: vec![],
                enabled: true,
                chatgpt: Some(Config::default()),
            }
        };
        connection.chatgpt.as_mut().unwrap().display(Some(&account));
        let old = self.secrets.account(&connection.id).map(str::to_owned);
        let value = account.encode()?;
        self.secrets.replace_account(&connection.id, old.as_deref(), Some(&value))?;
        if prior.is_some() {
            let index = self.chatgpt_index(&connection.id)?;
            self.state.connections[index] = connection.clone();
        } else {
            self.state.connections.push(connection.clone());
            if let Err(error) = self.save() {
                self.state.connections.pop();
                self.secrets.replace_account(&connection.id, Some(&value), None)?;
                return Err(error);
            }
        }
        Ok(connection)
    }

    pub fn confirm_chatgpt(&mut self, id: &str) -> Result<(), String> {
        let index = self.chatgpt_index(id)?;
        let config = self.state.connections[index].chatgpt.as_mut().unwrap();
        if config.status != Status::Confirm {
            return Err(DISABLED.into());
        }
        config.confirmed = true;
        config.status = Status::Connected;
        if let Err(error) = self.save() {
            let config = self.state.connections[index].chatgpt.as_mut().unwrap();
            config.confirmed = false;
            config.status = Status::Confirm;
            return Err(error);
        }
        Ok(())
    }

    pub fn chatgpt_handle(&self, id: &str) -> Result<AccountHandle, String> {
        let c = &self.state.connections[self.chatgpt_index(id)?];
        if !c.chatgpt.as_ref().unwrap().confirmed {
            return Err(DISABLED.into());
        }
        let account = Account::read(&self.secrets, id)?;
        if account.status() == Status::Permission {
            return Err(DISABLED.into());
        }
        let session = account.session.ok_or(SIGN_IN)?;
        Ok(AccountHandle {
            folder: self.folder.clone(),
            id: id.into(),
            generation: session.generation,
        })
    }

    pub(in crate::store) fn chatgpt_provider(&self, id: &str, model: Option<&crate::Model>) -> Result<HttpProvider, String> {
        let c = &self.state.connections[self.chatgpt_index(id)?];
        if !c.enabled {
            return Err("Switch on the ChatGPT connection in Settings › Providers.".into());
        }
        let handle = self.chatgpt_handle(id)?;
        if c.models.is_empty()
            || c.base_url != CHATGPT_API
            || c.format != WireFormat::OpenaiResponses
            || model.is_some_and(|m| m.format.is_some() || !c.models.iter().any(|listed| listed.id == m.id))
        {
            return Err("Choose a model offered by this ChatGPT connection.".into());
        }
        Ok(HttpProvider::chatgpt(crate::identity::app(), std::sync::Arc::new(handle)))
    }

    pub fn save_chatgpt_models(&mut self, id: &str, catalogue: Catalogue) -> Result<(), String> {
        self.reload_chatgpt()?;
        if self.chatgpt_handle(id)?.generation != catalogue.generation {
            return Err(SIGN_IN.into());
        }
        let index = self.chatgpt_index(id)?;
        let mut updated = self.state.connections[index].clone();
        updated.models = updated.chatgpt.as_mut().unwrap().merge(catalogue);
        let previous = std::mem::replace(&mut self.state.connections[index], updated);
        if let Err(error) = self.save() {
            self.state.connections[index] = previous;
            return Err(error);
        }
        Ok(())
    }

    pub fn disconnect_chatgpt(&mut self, id: &str, remove: bool) -> Result<Revocation, String> {
        let index = self.chatgpt_index(id)?;
        self.reload_chatgpt()?;
        let original = self.secrets.account(id).map(str::to_owned);
        let mut account = match Account::read(&self.secrets, id) {
            Ok(account) => account,
            Err(_) if remove => Account::default(),
            Err(error) => return Err(error),
        };
        let refresh = account.session.take().map(|s| s.refresh).unwrap_or_default();
        let retained = if remove { None } else { Some(account.encode()?) };
        self.secrets.replace_account(id, original.as_deref(), retained.as_deref())?;
        if remove {
            self.state.connections.remove(index);
            self.save()?;
        } else {
            self.load_chatgpt();
        }
        Ok(Revocation {
            client_id: account.client_id,
            refresh,
        })
    }
}
