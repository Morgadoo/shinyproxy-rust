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

//! The connections to Redis.
//!
//! Every request to an app needs Redis several times (the session, the app, the heartbeat), and opening a
//! connection costs more than the command it is opened for: three round trips instead of one, a new thread or
//! task in Redis, and a port of this machine that stays in `TIME_WAIT` for a minute. So the connections are
//! kept, in two forms:
//!
//! * one *shared* connection for the asynchronous code. It is multiplexed: the commands of all requests are
//!   sent over it without waiting for each other, and no worker thread is blocked;
//! * a *pool* of plain connections for the synchronous code (starting and stopping apps, the scaler, ...).
//!
//! Both replace a connection that broke, so a restart of Redis is not visible beyond the time it takes.

use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use redis::aio::MultiplexedConnection;
use redis::{ConnectionLike, FromRedisValue, RedisResult, Value};

/// How long connecting may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long an answer may take; without a limit a connection that was cut without a reset (a firewall, a
/// machine that disappeared) would hold its caller for the time-out of the operating system.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
/// A pooled connection that was idle for longer is checked before it is used: Redis (`timeout`) and load
/// balancers close idle connections.
const CHECK_AFTER: Duration = Duration::from_secs(1);
/// How many idle connections are kept.
const MAX_IDLE: usize = 16;

/// The connections of one server, shared by all its stores.
#[derive(Clone)]
pub(super) struct Connections {
    client: redis::Client,
    idle: Arc<Mutex<Vec<(redis::Connection, Instant)>>>,
    shared: Arc<RwLock<Option<Shared>>>,
    /// Held while the shared connection is opened, so that a burst of requests opens one.
    connecting: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone)]
struct Shared {
    connection: MultiplexedConnection,
    /// Tells a connection from the one that replaced it.
    id: Arc<()>,
}

impl Connections {
    pub(super) fn new(client: redis::Client) -> Self {
        Connections {
            client,
            idle: Arc::default(),
            shared: Arc::default(),
            connecting: Arc::default(),
        }
    }

    /// A connection for synchronous code; it returns to the pool when it is dropped.
    pub(super) fn pooled(&self) -> RedisResult<PooledConnection> {
        loop {
            let candidate = self.idle.lock().expect("redis pool lock").pop();
            let Some((mut connection, since)) = candidate else {
                break;
            };
            if since.elapsed() < CHECK_AFTER || connection.check_connection() {
                return Ok(self.wrap(connection));
            }
        }
        let connection = self.client.get_connection_with_timeout(CONNECT_TIMEOUT)?;
        connection.set_read_timeout(Some(RESPONSE_TIMEOUT))?;
        connection.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
        Ok(self.wrap(connection))
    }

    fn wrap(&self, connection: redis::Connection) -> PooledConnection {
        PooledConnection {
            connection: Some(connection),
            broken: false,
            idle: self.idle.clone(),
        }
    }

    /// Runs a command on the shared connection.
    ///
    /// A command that fails because the connection was lost is sent once more over a new one. It may then run
    /// twice, so this is only for commands where that makes no difference.
    pub(super) async fn query<T: FromRedisValue>(&self, command: &redis::Cmd) -> RedisResult<T> {
        let mut retried = false;
        loop {
            let mut shared = self.shared().await?;
            let error = match command.query_async(&mut shared.connection).await {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            if !error.is_io_error() {
                return Err(error);
            }
            self.forget(&shared);
            if retried || error.is_timeout() {
                return Err(error);
            }
            retried = true;
        }
    }

    async fn shared(&self) -> RedisResult<Shared> {
        if let Some(shared) = self.current() {
            return Ok(shared);
        }
        let _connecting = self.connecting.lock().await;
        if let Some(shared) = self.current() {
            return Ok(shared);
        }
        let config = redis::AsyncConnectionConfig::new()
            .set_connection_timeout(CONNECT_TIMEOUT)
            .set_response_timeout(RESPONSE_TIMEOUT);
        let shared = Shared {
            connection: self
                .client
                .get_multiplexed_async_connection_with_config(&config)
                .await?,
            id: Arc::new(()),
        };
        *self.shared.write().expect("redis connection lock") = Some(shared.clone());
        Ok(shared)
    }

    fn current(&self) -> Option<Shared> {
        self.shared.read().expect("redis connection lock").clone()
    }

    /// Drops the shared connection, unless another request replaced it already.
    fn forget(&self, broken: &Shared) {
        let mut shared = self.shared.write().expect("redis connection lock");
        if shared
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(&current.id, &broken.id))
        {
            *shared = None;
        }
    }
}

/// A connection of the pool.
pub(super) struct PooledConnection {
    /// Only `None` while it is dropped.
    connection: Option<redis::Connection>,
    /// After an I/O error (also a time-out, whose answer may still arrive) the connection cannot be used by
    /// anybody else.
    broken: bool,
    idle: Arc<Mutex<Vec<(redis::Connection, Instant)>>>,
}

impl PooledConnection {
    fn run<T>(
        &mut self,
        command: impl FnOnce(&mut redis::Connection) -> RedisResult<T>,
    ) -> RedisResult<T> {
        let result = command(self.connection.as_mut().expect("an open connection"));
        if result.as_ref().is_err_and(|error| error.is_io_error()) {
            self.broken = true;
        }
        result
    }
}

impl ConnectionLike for PooledConnection {
    fn req_packed_command(&mut self, command: &[u8]) -> RedisResult<Value> {
        self.run(|connection| connection.req_packed_command(command))
    }

    fn req_packed_commands(
        &mut self,
        commands: &[u8],
        offset: usize,
        count: usize,
    ) -> RedisResult<Vec<Value>> {
        self.run(|connection| connection.req_packed_commands(commands, offset, count))
    }

    fn get_db(&self) -> i64 {
        self.connection
            .as_ref()
            .map_or(0, redis::Connection::get_db)
    }

    fn check_connection(&mut self) -> bool {
        self.run(|connection| Ok(connection.check_connection()))
            .unwrap_or(false)
    }

    fn is_open(&self) -> bool {
        !self.broken
            && self
                .connection
                .as_ref()
                .is_some_and(redis::Connection::is_open)
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        if !self.is_open() {
            return;
        }
        let Some(connection) = self.connection.take() else {
            return;
        };
        // a poisoned lock only means that the connection is closed instead of kept
        if let Ok(mut idle) = self.idle.lock() {
            if idle.len() < MAX_IDLE {
                idle.push((connection, Instant::now()));
            }
        }
    }
}
