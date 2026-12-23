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

//! Golden test for the canonical YAML rendering that the ShinyProxy instance id is derived from.
//!
//! The `*.expected.yml` fixtures were produced with the Jackson and snakeyaml-engine libraries of ShinyProxy
//! 3.2.6 (`YAMLMapper` with sorted keys, see `docs/COMPATIBILITY.md` for the reference program), so this test
//! verifies byte compatibility for the tricky cases: string escaping, unicode, empty collections, nested
//! sequences, nulls and numbers, and for a realistic configuration with long strings, block scalars, YAML 1.1
//! booleans and anchors.

use containerproxy::util::{canonical_yaml_of, sha1_of_yaml};

const FIXTURES: &[(&str, &str, &str)] = &[
    (
        include_str!("fixtures/canonical-edge.yml"),
        include_str!("fixtures/canonical-edge.expected.yml"),
        "c8b3cc1086063446f3234b7c89e61d2c70f898e1",
    ),
    (
        include_str!("fixtures/canonical-realistic.yml"),
        include_str!("fixtures/canonical-realistic.expected.yml"),
        "d095d282545ecab29db48aca20d50ecedec5c955",
    ),
];

#[test]
fn renders_the_same_canonical_yaml_as_jackson() {
    for (input, expected, _) in FIXTURES {
        assert_eq!(canonical_yaml_of(input).expect("fixture parses"), *expected);
    }
}

#[test]
fn hashes_to_the_value_computed_by_java() {
    for (input, _, hash) in FIXTURES {
        assert_eq!(sha1_of_yaml(input).as_deref(), Some(*hash));
    }
}
