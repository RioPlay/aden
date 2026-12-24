// Copyright (c) 2026 RioPlay
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Streaming projection for readers that only need source spans from a v1 snapshot.

use aden_core::{Document, EdgeType, SourceSpan};
use serde::de::{MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::fmt;

#[derive(Deserialize)]
pub(super) struct SpanPayload {
    #[serde(deserialize_with = "project_documents")]
    pub(super) docs: HashMap<String, SourceSpan>,
    #[serde(deserialize_with = "consume_edges")]
    _edges: (),
}

fn project_documents<'de, D>(deserializer: D) -> Result<HashMap<String, SourceSpan>, D::Error>
where
    D: Deserializer<'de>,
{
    struct Project;
    impl<'de> Visitor<'de> for Project {
        type Value = HashMap<String, SourceSpan>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a snapshot document map")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
            let mut spans = HashMap::new();
            while let Some((anchor, document)) = map.next_entry::<String, Document>()? {
                let span = document
                    .source_span
                    .or_else(|| SourceSpan::from_attributes(&document.attributes));
                if let Some(span) = span {
                    spans.insert(anchor, span);
                } else {
                    // Match HashMap deserialization's last-value semantics.
                    spans.remove(&anchor);
                }
            }
            Ok(spans)
        }
    }
    deserializer.deserialize_map(Project)
}

fn consume_edges<'de, D>(deserializer: D) -> Result<(), D::Error>
where
    D: Deserializer<'de>,
{
    struct Consume;
    impl<'de> Visitor<'de> for Consume {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a snapshot edge sequence")
        }

        fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<(), S::Error> {
            // Still validate both endpoint strings and the edge type of every edge.
            while seq
                .next_element::<(Endpoint, Endpoint, EdgeType)>()?
                .is_some()
            {}
            Ok(())
        }
    }
    deserializer.deserialize_seq(Consume)
}

struct Endpoint;

impl<'de> Deserialize<'de> for Endpoint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Consume;
        impl Visitor<'_> for Consume {
            type Value = Endpoint;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an edge endpoint string")
            }

            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Endpoint, E> {
                Ok(Endpoint)
            }
        }
        deserializer.deserialize_string(Consume)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{decode_payload_reader, encode_snapshot};
    use std::io::Cursor;

    #[test]
    fn source_span_projection_preserves_locations_and_rejects_truncated_edges() {
        let span = SourceSpan {
            file: "src/lib.rs".into(),
            start_line: 2,
            end_line: 4,
            start_byte: 0,
            end_byte: 0,
        };
        let docs = HashMap::from([
            (
                "explicit".into(),
                Document {
                    source_span: Some(span.clone()),
                    ..Document::default()
                },
            ),
            (
                "legacy".into(),
                Document {
                    attributes: span.to_attributes(),
                    ..Document::default()
                },
            ),
            ("no_span".into(), Document::default()),
        ]);
        let edges = [("explicit".into(), "legacy".into(), EdgeType::Calls)];
        let bytes = encode_snapshot(&docs, &edges).unwrap();
        let read = |data: &[u8]| {
            decode_payload_reader::<SpanPayload, _>(Cursor::new(data), data.len() as u64, 64)
        };
        let projected = read(&bytes).unwrap();
        assert_eq!(
            projected.docs,
            HashMap::from([("explicit".into(), span.clone()), ("legacy".into(), span)])
        );
        assert!(read(&bytes[..bytes.len() - 1]).is_err());
    }
}
