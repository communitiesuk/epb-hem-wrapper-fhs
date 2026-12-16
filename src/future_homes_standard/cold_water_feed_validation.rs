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
