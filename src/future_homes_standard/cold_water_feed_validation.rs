use crate::future_homes_standard::input::InputForProcessing;
use anyhow::{anyhow, bail};
use home_energy_model::ArcStr;
use indexmap::IndexMap;

/// Validate that every hot water source and pre-heated tank names a cold feed it can use.
///
/// The core resolves a ColdWaterSource name against the declared cold water sources, then the
/// pre-heated water sources, then the WWHRS, and fails part way through the simulation when none
/// matches. The schema can only constrain the name to be a string, because the names it may take
/// are the keys of other objects in the same input.
///
/// The core also lets each pre-heated water source and WWHRS feed only one hot water source or
/// pre-heated tank, so that the heat it recovers is counted once, and refuses an input in which
/// two name the same one. A declared cold water source, such as the mains, may feed any number.
///
/// This runs before the wrapper branches by mode: notional and FEE preprocessing replace the hot
/// water source and remove the pre-heated tank and WWHRS, so a later check would refuse the input
/// in the actual mode while accepting it in the others. One input file has to get one verdict.
///
/// Returns an error if a hot water source or pre-heated tank names an undeclared cold feed, or if
/// more than one of them uses the same pre-heated water source or WWHRS.
#[allow(unused)]
pub(crate) fn validate_cold_water_feeds(input: &InputForProcessing) -> anyhow::Result<()> {
    let feed_names = input.all_cold_water_feed_names()?;
    let cold_water_sources = input.root_object("ColdWaterSource")?;

    let mut fed_by = IndexMap::<ArcStr, Vec<ArcStr>>::new();
    for section in ["HotWaterSource", "PreHeatedWaterSource"] {
        let Some(sources) = input.optional_root_object(section)? else {
            continue;
        };
        for (source_name, source) in sources {
            let Some(feed) = source.get("ColdWaterSource").filter(|feed| !feed.is_null()) else {
                continue;
            };
            let feed = feed.as_str().ok_or_else(|| {
                anyhow!("{section} '{source_name}' ColdWaterSource is not a string")
            })?;
            let where_ = if section == "HotWaterSource" {
                section.to_string()
            } else {
                format!("{section} '{source_name}'")
            };
            if !feed_names.contains(&ArcStr::from(feed)) {
                bail!(
                    "{} names ColdWaterSource '{}', which is not a declared cold water source, pre-heated water source or WWHRS.",
                    where_,
                    feed
                );
            }
            if !cold_water_sources.contains_key(feed) {
                fed_by.entry(feed.into()).or_default().push(where_.into());
            }
        }
    }
    for (feed, entries) in fed_by.iter() {
        if entries.len() > 1 {
            bail!(
                "ColdWaterSource '{}' is named by {}. A pre-heated water source or WWHRS can feed only one hot water source or pre-heated tank.",
                feed,
                entries.join(" and ")
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dwelling on mains water whose cylinder is fed from the given cold feed.
    fn project(hot_water_feed: &str, sections: &serde_json::Value) -> InputForProcessing {
        let mut base = serde_json::json!({
            "ColdWaterSource": {"mains water": {}},
            "HotWaterSource": {
                "hw cylinder": {"type": "CombiBoiler", "ColdWaterSource": hot_water_feed}
            },
        });
        for (key, value) in sections.as_object().unwrap() {
            base[key] = value.clone();
        }
        InputForProcessing { input: base }
    }
    #[test]
    fn test_does_not_error_for_a_declared_cold_water_source() {
        // Given a hot water source fed from the declared mains
        let sections = serde_json::json!({});
        let project = project("mains water", &sections);
        // When validation is called
        // Then no error is raised
        assert!(validate_cold_water_feeds(&project).is_ok());
    }

    #[test]
    fn test_does_not_error_for_a_declared_wwhrs() {
        // Given a hot water source fed through a declared WWHRS
        let sections = serde_json::json!({
            "WWHRS": {"WWHRS1": {"ColdWaterSource": "mains water"}}
        });
        let project = project("WWHRS1", &sections);

        assert!(validate_cold_water_feeds(&project).is_ok());
    }

    #[test]
    fn test_does_not_error_for_a_declared_pre_heated_water_source() {
        // Given a hot water source fed from a declared pre-heated tank, itself fed from mains
        let sections = serde_json::json!({
            "PreHeatedWaterSource": {"preheated tank": {"ColdWaterSource": "mains water"}}
        });
        let project = project("preheated tank", &sections);

        assert!(validate_cold_water_feeds(&project).is_ok());
    }

    #[test]
    fn test_error_when_a_hot_water_source_names_an_undeclared_feed() {
        // Given a hot water source whose feed is invalid, which the schema accepts
        let sections = serde_json::json!({});
        let project = project("invalid water source", &sections);

        let error = validate_cold_water_feeds(&project).unwrap_err();

        assert_eq!(
            error.to_string(),
            "HotWaterSource names ColdWaterSource 'invalid water source', which is not a declared cold water source, pre-heated water source or WWHRS."
        );
    }
    #[test]
    fn test_error_when_a_pre_heated_tank_names_an_undeclared_feed() {
        // Given a pre-heated tank fed from a header tank the dwelling does not have
        let sections = serde_json::json!({
            "PreHeatedWaterSource": {"preheated tank": {"ColdWaterSource": "header tank"}}
        });
        let project = project("preheated tank", &sections);

        let error = validate_cold_water_feeds(&project).unwrap_err();

        assert_eq!(
            error.to_string(),
            "PreHeatedWaterSource 'preheated tank' names ColdWaterSource 'header tank', which is not a declared cold water source, pre-heated water source or WWHRS."
        );
    }
    #[test]
    fn test_error_when_a_wwhrs_feed_is_named_but_none_is_declared() {
        // Given a hot water source fed through a WWHRS, in a dwelling declaring none
        let sections = serde_json::json!({});
        let project = project("WWHRS1", &sections);

        let error = validate_cold_water_feeds(&project).unwrap_err();
        assert!(error.to_string().contains("'WWHRS1'"));
    }
    #[test]
    fn test_error_when_a_wwhrs_feeds_two_entries() {
        // Given a WWHRS feeding both the hot water source and the pre-heated tank ahead of it
        let sections = serde_json::json!({
            "WWHRS": {"WWHRS1": {"ColdWaterSource": "mains water"}},
            "PreHeatedWaterSource": {"preheated tank": {"ColdWaterSource": "WWHRS1"}}
        });
        let project = project("WWHRS1", &sections);

        let error = validate_cold_water_feeds(&project).unwrap_err();
        // Then an error is raised naming the WWHRS and both entries it feeds, rather than the
        // actual mode failing in the core while the other modes pass
        assert_eq!(
            error.to_string(),
            "ColdWaterSource 'WWHRS1' is named by HotWaterSource and PreHeatedWaterSource 'preheated tank'. A pre-heated water source or WWHRS can feed only one hot water source or pre-heated tank."
        );
    }

    #[test]
    fn test_error_when_a_pre_heated_tank_feeds_two_entries() {
        // Given a pre-heated tank feeding both the hot water source and a second pre-heated tank
        let sections = serde_json::json!({
            "PreHeatedWaterSource": {
                "preheated tank": {"ColdWaterSource": "mains water"},
                "second tank": {"ColdWaterSource": "preheated tank"}
            }
        });
        let project = project("preheated tank", &sections);

        let error = validate_cold_water_feeds(&project).unwrap_err();
        // Then an error is raised naming the shared tank and both entries it feeds
        assert!(error.to_string().starts_with(
            "ColdWaterSource 'preheated tank' is named by HotWaterSource and PreHeatedWaterSource 'second tank'."
        ));
    }

    #[test]
    fn test_does_not_error_for_a_cold_water_source_feeding_several_entries() {
        // Given the mains feeding the hot water source, a pre-heated tank and a WWHRS
        let sections = serde_json::json!({
            "WWHRS": {"WWHRS1": {"ColdWaterSource": "mains water"}},
            "PreHeatedWaterSource": {"preheated tank": {"ColdWaterSource": "mains water"}}
        });
        let project = project("mains water", &sections);
        // No error is raised, as the core limits only pre-heated tanks and WWHRS to one
        assert!(validate_cold_water_feeds(&project).is_ok());
    }

    #[test]
    fn test_does_not_error_for_a_shared_name_the_core_resolves_to_a_cold_water_source() {
        // Given a WWHRS that shares its name with the mains, and two entries naming it
        let sections = serde_json::json!({
            "WWHRS": {"mains water": {"ColdWaterSource": "mains water"}},
            "PreHeatedWaterSource": {"preheated tank": {"ColdWaterSource": "mains water"}}
        });
        let project = project("mains water", &sections);
        // When validation is called
        // Then no error is raised, as the core resolves the name to the mains before the WWHRS
        assert!(validate_cold_water_feeds(&project).is_ok());
    }

    #[test]
    fn test_ignores_a_hot_water_source_without_a_cold_feed() {
        // Given a hot water source that declares no cold feed
        let mut project = project("mains water", &serde_json::json!({}));
        project.input["HotWaterSource"]["hw cylinder"]
            .as_object_mut()
            .unwrap()
            .remove("ColdWaterSource");
        assert!(validate_cold_water_feeds(&project).is_ok());
    }
}
