/*
 * ShinyProxy
 *
 * Copyright (C) 2016-2026 Open Analytics
 *
 * ===========================================================================
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the Apache License as published by
 * The Apache Software Foundation, either version 2 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 * Apache License for more details.
 *
 * You should have received a copy of the Apache License
 * along with this program.  If not, see <http://www.apache.org/licenses/>
 */

//! Ends the open WebSockets of an app or a session.
//!
//! Access is checked when a WebSocket is opened, and it then stays open for hours. So it has to be closed when
//! that access ends: when the app stops (its shared container may already serve the next user) and when the user
//! logs out. In Java the `HeartbeatService` does this (`onProxyStoppedEvent`, `onSessionDestroyedEvent`).

use dashmap::mapref::entry::Entry;
use dashmap::DashMap;
use tokio_util::sync::CancellationToken;

/// What a tunnel depends on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Owner {
    /// The app, by its proxy id.
    Proxy(String),
    /// The session of the browser.
    Session(String),
}

/// The open tunnels.
#[derive(Debug, Default)]
pub struct Tunnels {
    /// A token per owner and the number of tunnels that wait for it.
    open: DashMap<Owner, (CancellationToken, usize)>,
}

impl Tunnels {
    /// Registers a tunnel; it has to end when the token is cancelled. Every call needs a [`Tunnels::closed`].
    pub fn opened(&self, owner: Owner) -> CancellationToken {
        let mut entry = self.open.entry(owner).or_default();
        entry.1 += 1;
        entry.0.clone()
    }

    /// Forgets a tunnel.
    pub fn closed(&self, owner: Owner) {
        if let Entry::Occupied(mut entry) = self.open.entry(owner) {
            entry.get_mut().1 = entry.get().1.saturating_sub(1);
            if entry.get().1 == 0 {
                entry.remove();
            }
        }
    }

    /// Ends all tunnels of an owner.
    pub fn end(&self, owner: &Owner) {
        if let Some(entry) = self.open.get(owner) {
            entry.0.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_the_tunnels_of_one_owner() {
        let tunnels = Tunnels::default();
        let app = || Owner::Proxy("a".to_string());
        let first = tunnels.opened(app());
        let second = tunnels.opened(app());
        let other = tunnels.opened(Owner::Session("a".to_string()));

        tunnels.closed(app());
        tunnels.end(&app());
        assert!(first.is_cancelled() && second.is_cancelled());
        assert!(!other.is_cancelled());

        // nothing is left behind, and the next tunnel of the same owner starts afresh
        tunnels.closed(app());
        tunnels.closed(Owner::Session("a".to_string()));
        assert!(tunnels.open.is_empty());
        assert!(!tunnels.opened(app()).is_cancelled());
    }
}
