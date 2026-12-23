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

//! Small helpers shared across the engine.

pub mod canonical_yaml;
pub mod clean_html;
pub mod sha1;

pub use canonical_yaml::{canonical_yaml_of, to_canonical_yaml};
pub use clean_html::{clean_html, clean_html_opt};
pub use sha1::{sha1_hex, sha1_of_value, sha1_of_yaml};

/// The client for requests to identity providers and web services. It has a time-out, so a provider that does
/// not answer does not hold the logins (and their connections) forever.
pub fn http_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(10))
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default()
        })
        .clone()
}

/// A value of a client for a log message: on one line, so it cannot forge other log lines, and not too long.
pub fn for_log(value: &str) -> String {
    const LONGEST: usize = 200;
    let mut text: String = value
        .chars()
        .take(LONGEST)
        .map(|character| {
            if character.is_control() {
                '\u{fffd}'
            } else {
                character
            }
        })
        .collect();
    if value.chars().nth(LONGEST).is_some() {
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_value_cannot_add_a_log_line() {
        assert_eq!(super::for_log("jack"), "jack");
        assert_eq!(
            super::for_log("x\n2026 INFO\u{1b}[0m"),
            "x\u{fffd}2026 INFO\u{fffd}[0m"
        );
        assert_eq!(super::for_log(&"é".repeat(5000)).chars().count(), 201);
    }
}
