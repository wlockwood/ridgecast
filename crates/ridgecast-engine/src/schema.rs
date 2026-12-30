//! Disk contract independent of the binary release and archive container.
//! Historical files omitted this tag. Recognised older writers are upgraded
//! in memory, so the next explicit save always writes the current contract.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub enum Version {
    #[default]
    #[serde(rename = "1.0")]
    Current,
}

/// Preserve unrecognised data without cloning large objects on every frame.
pub type Extensions = std::sync::Arc<std::collections::BTreeMap<String, serde_json::Value>>;

impl<'de> serde::Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let tag = String::deserialize(d)
            .map_err(|_| serde::de::Error::custom("schema_version must be a string"))?;
        match tag.as_str() {
            "1.0" | "0.5.0" | "0.4.0" => Ok(Self::Current),
            _ => Err(serde::de::Error::custom(
                "Unsupported schema_version. Use 1.0, 0.5.0 or 0.4.0.",
            )),
        }
    }
}
#[cfg(test)]
mod tests {
    use crate::network_file::{deserialize_network_state, serialize_network_state};
    use serde_json::{Value, json};

    #[test]
    fn project_migration_matrix_retains_extensions_across_encodings() {
        for tag in [None, Some("0.4.0"), Some("0.5.0"), Some("1.0")] {
            let mut input = json!({"nodes":[{"id":1,"lat":1.,"lon":-2.,"new_node_field":["one",null]}],
                "links":[],"new_field":{"a":2},"hex_size":80.});
            if let Some(tag) = tag {
                input["schema_version"] = json!(tag);
            }
            if tag == Some("1.0") {
                input["nodes"][0]["radio"] = json!({"site":9,"frequency_hz":915000000});
            }
            for src in [true, false] {
                let text = if src {
                    input.to_string()
                } else {
                    serde_yaml::to_string(&input).unwrap()
                };
                let (mesh, _) = deserialize_network_state(&text, src).unwrap();
                let mut state = mesh.to_state();
                std::sync::Arc::make_mut(&mut state.config.extensions)
                    .insert("future".into(), json!([false, 1]));
                for dst in [true, false] {
                    let out = serialize_network_state(&state, dst).unwrap();
                    let value: Value = if dst {
                        serde_json::from_str(&out).unwrap()
                    } else {
                        serde_yaml::from_str(&out).unwrap()
                    };
                    assert_eq!(value["schema_version"], "1.0");
                    assert_eq!(value["new_field"], input["new_field"]);
                    assert_eq!(
                        value["nodes"][0]["new_node_field"],
                        input["nodes"][0]["new_node_field"]
                    );
                    assert_eq!(value["config"]["future"], json!([false, 1]));
                    let (copy, _) = deserialize_network_state(&out, dst).unwrap();
                    assert_eq!(copy.get_node(1), mesh.get_node(1));
                    assert_eq!(copy.config.coverage_hex_resolution_m, 80.);
                    assert_eq!(copy.config.extensions, state.config.extensions);
                    assert_eq!(copy.config.file_extensions, state.extensions);
                }
            }
        }
    }

    #[test]
    fn malformed_tags_never_fall_back_to_legacy() {
        for bad in [
            json!("2.0"),
            json!(1),
            json!(null),
            json!({"1.0":null}),
            json!(["1.0"]),
        ] {
            for id in [json!(1), json!("old-site")] {
                let v =
                    json!({"schema_version":bad,"nodes":[{"id":id,"lat":1,"lon":2}],"links":[]});
                for (text, src) in [
                    (v.to_string(), true),
                    (serde_yaml::to_string(&v).unwrap(), false),
                ] {
                    let error = deserialize_network_state(&text, src).err().unwrap();
                    assert!(error.contains("schema_version"), "{error}");
                }
            }
            let site = json!({"schema_version":bad,"version":2,"resolution_m":20,"results":[]});
            assert!(serde_json::from_value::<crate::site_export::SiteFinderExport>(site).is_err());
        }
    }
    #[test]
    fn site_sessions_preserve_extra_metadata() {
        for version in [1, 2] {
            let site =
                json!({"version":version,"resolution_m":20,"results":[],"source_note":"lab"});
            let decoded: crate::site_export::SiteFinderExport =
                serde_json::from_value(site).unwrap();
            let saved = serde_json::to_value(decoded).unwrap();
            assert_eq!(saved["schema_version"], "1.0");
            assert_eq!(saved["source_note"], "lab");
        }
    }
}
