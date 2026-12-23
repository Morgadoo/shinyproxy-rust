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

//! The ShinyProxy web layer: state, page models and request handlers.

pub mod admin;
pub mod api;
pub mod apps;
pub mod issue;
pub mod management;
pub mod model;
pub mod monitoring;
pub mod oidc;
pub mod openapi;
pub mod protection;
pub mod router;
pub mod server;
pub mod state;

pub use router::router;
pub use state::{AppState, StateError};
