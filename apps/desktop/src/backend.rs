use std::sync::Arc;
use std::time::Duration;

use blazar_hub::state::{AppState, EventFrame, ServerEvent};
use reqwest::Method;
use tokio::sync::{Notify, broadcast};

use crate::remote::RemoteHub;

pub const REMOTE_INVITE: &str = "远程模式下，邀请要在 hub 所在的机器上导入";

pub enum Hub {
    Embedded { state: Arc<AppState>, url: String },
    Remote(Arc<RemoteHub>),
}

pub struct Watch {
    bus: Option<broadcast::Receiver<EventFrame>>,
    wanted: fn(&ServerEvent) -> bool,
    kick: Option<Arc<Notify>>,
    every: Option<Duration>,
}

impl Watch {
    pub async fn next(&mut self) -> bool {
        let every = self.every;
        let tick = async move {
            match every {
                Some(d) => tokio::time::sleep(d).await,
                None => std::future::pending().await,
            }
        };
        let kick = self.kick.clone();
        let kicked = async move {
            match kick {
                Some(k) => k.notified().await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(tick, kicked);
        let Some(bus) = self.bus.as_mut() else {
            tokio::select! {
                () = &mut tick => {}
                () = &mut kicked => {}
            }
            return true;
        };
        loop {
            tokio::select! {
                () = &mut tick => return true,
                () = &mut kicked => return true,
                event = bus.recv() => match event {
                    Ok(e) if (self.wanted)(&e.event) => return true,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => return true,
                    Err(broadcast::error::RecvError::Closed) => return false,
                },
            }
        }
    }
}

impl Hub {
    pub fn remote(&self) -> Option<&Arc<RemoteHub>> {
        match self {
            Self::Embedded { .. } => None,
            Self::Remote(r) => Some(r),
        }
    }

    pub async fn local_roots(&self) -> Result<Vec<String>, String> {
        match self {
            Self::Embedded { state, .. } => blazar_hub::api::local_roots(state)
                .await
                .map_err(|e| e.to_string()),
            Self::Remote(_) => Err("远程 hub 的文件不在这台电脑上".into()),
        }
    }

    pub fn url(&self) -> &str {
        match self {
            Self::Embedded { url, .. } => url,
            Self::Remote(r) => &r.base,
        }
    }

    pub fn watch_inbox(&self) -> Watch {
        match self {
            Self::Embedded { state, .. } => Watch {
                bus: Some(state.bus.subscribe()),
                wanted: |e| matches!(e, ServerEvent::InboxChanged),
                kick: None,
                every: Some(Duration::from_secs(60)),
            },
            Self::Remote(r) => Watch {
                bus: None,
                wanted: |_| false,
                kick: Some(r.inbox_kick.clone()),
                every: Some(Duration::from_secs(20)),
            },
        }
    }

    pub fn inbox_maybe_changed(&self) {
        if let Self::Remote(r) = self {
            r.inbox_kick.notify_one();
        }
    }

    pub fn accounts_changed(&self) {
        match self {
            Self::Embedded { state, .. } => state.emit(ServerEvent::AccountsChanged),
            Self::Remote(r) => r.accounts_kick.notify_one(),
        }
    }

    pub async fn unread(&self) -> Result<i64, String> {
        match self {
            Self::Embedded { state, .. } => Ok(blazar_hub::inbox::unread(state).await),
            Self::Remote(r) => {
                let v = r.request(Method::GET, "/api/inbox/count", None).await?;
                v["unread"]
                    .as_i64()
                    .ok_or_else(|| "hub 回复里没有未读数".to_owned())
            }
        }
    }

    pub fn accept_invite(&self, text: String) -> Result<(), &'static str> {
        match self {
            Self::Embedded { state, .. } => {
                state.mesh_ctx.set_pending_invite(text);
                Ok(())
            }
            Self::Remote(_) => Err(REMOTE_INVITE),
        }
    }

    pub fn shutdown(&self) {
        if let Self::Remote(r) = self {
            r.shutdown();
        }
    }
}
