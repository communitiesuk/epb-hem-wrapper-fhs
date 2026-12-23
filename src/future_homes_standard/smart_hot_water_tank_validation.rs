use crate::future_homes_standard::input::InputForProcessing;
use anyhow::bail;
use serde_json::Value as JsonValue;

/// Validate that every smart hot water tank has heat sources sharing one heater position.
///
/// The core rejects a smart hot water tank unless it has at least one heat source and all of
/// them declare the same `heater_position`. JSON Schema cannot express that every entry of an
/// object agrees on one value, so the check is made here, for the hot water cylinder and a
/// pre-heated tank alike, either of which may be a smart tank. Positions are compared exactly,
/// as the core compares them, so that the wrapper and the core cannot disagree. A heat source
/// may omit its position only where it is the cylinder's single heat source, so an omitted
/// position has no other to disagree with.
///
/// This runs before the wrapper branches by mode: notional preprocessing rebuilds the cylinder
/// as a storage tank with a single heat source and removes the pre-heated tank, so a later check
/// would refuse the input in the actual modes while accepting it in the notional ones. One input
/// file has to get one verdict.
///
/// # Errors
///
/// Returns an error if a smart hot water tank has no heat sources, or has heat sources at different
/// heater positions.
pub(crate) fn validate_smart_hot_water_tank_heater_positions(
    input: &InputForProcessing,
) -> anyhow::Result<()> {
    for (label, tank) in labelled_tanks(input)? {
        if tank["type"] != "SmartHotWaterTank" {
            continue;
        }

        let mut heater_positions = Vec::new();

        if let Some(heat_sources) = tank["HeatSource"].as_object() {
            for (name, heat_source) in heat_sources {
                heater_positions.push((name, heat_source["heater_position"].as_f64()));
            }
        }

        if heater_positions.is_empty() {
            bail!("The smart hot water tank in {label} has no heat sources, but at least one is required.");
        }

        let first_position = heater_positions[0].1;

        if heater_positions
            .iter()
            .any(|(_, position)| *position != first_position)
        {
            heater_positions.sort_by_key(|(name, _)| *name);

            let mut descriptions = Vec::new();
            for (name, position) in &heater_positions {
                match position {
                    Some(value) => descriptions.push(format!("{name} at {value:?}")),
                    None => descriptions.push(format!("{name} at None")),
                }
            }

            let positions = descriptions.join(", ");

            bail!(
                "The smart hot water tank in {label} has heat sources at different heater positions ({positions}). Every heat source of a smart hot water tank must declare the same heater_position."
            );
        }
    }

    Ok(())
}

fn labelled_tanks(input: &InputForProcessing) -> anyhow::Result<Vec<(String, &JsonValue)>> {
    let mut tanks = Vec::new();

    let hot_water_sources = input.hot_water_source()?;

    for tank in hot_water_sources.values() {
        tanks.push(("HotWaterSource".to_string(), tank));
    }

    if let Some(preheated) = input.optional_root_object("PreHeatedWaterSource")? {
        for (name, tank) in preheated {
            tanks.push((format!("PreHeatedWaterSource '{name}'"), tank));
        }
    }

    Ok(tanks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A tank holding one immersion heater per name, at the given heater position.
    fn tank(tank_type: &str, heater_positions: &[(&str, f64)]) -> JsonValue {
        let mut tank = json!({"type": tank_type, "HeatSource": {}});
        for (name, heater_position) in heater_positions {
            tank["HeatSource"][*name] =
                json!({"type": "ImmersionHeater", "heater_position": heater_position});
        }
        tank
    }

    fn project(input: JsonValue) -> InputForProcessing {
        InputForProcessing { input }
    }

    #[test]
    fn test_does_not_error_when_heat_sources_share_a_position() {
        // Given a smart cylinder whose two heat sources are at the same height
        let cylinder = tank("SmartHotWaterTank", &[("immersion", 0.1), ("booster", 0.1)]);
        let project = project(json!({"HotWaterSource": {"hw cylinder": cylinder}}));
        // When validation is called
        // Then no error is raised
        assert!(validate_smart_hot_water_tank_heater_positions(&project).is_ok());
    }

    #[test]
    fn test_does_not_error_when_single_heat_source_omits_its_position() {
        // Given a smart cylinder whose only heat source omits its heater position, which the
        // schema accepts and the wrapper later supplies
        let project = project(json!({
            "HotWaterSource": {
                "hw cylinder": {
                    "type": "SmartHotWaterTank",
                    "HeatSource": {"immersion": {"type": "ImmersionHeater"}}
                }
            }
        }));
        // When validation is called
        // Then no error is raised
        assert!(validate_smart_hot_water_tank_heater_positions(&project).is_ok());
    }

    #[test]
    fn test_error_when_cylinder_heat_sources_differ() {
        // Given a smart cylinder whose two heat sources are at different heights, which the
        // schema accepts
        let cylinder = tank("SmartHotWaterTank", &[("immersion", 0.1), ("booster", 0.5)]);
        let project = project(json!({"HotWaterSource": {"hw cylinder": cylinder}}));
        // When validation is called
        let error = validate_smart_hot_water_tank_heater_positions(&project).unwrap_err();
        // Then an error is raised naming the tank and the positions found, rather than the core
        // failing once all four modes have been preprocessed
        assert_eq!(
            error.to_string(),
            "The smart hot water tank in HotWaterSource has heat sources at different heater positions (booster at 0.5, immersion at 0.1). Every heat source of a smart hot water tank must declare the same heater_position."
        );
    }

    #[test]
    fn test_error_when_pre_heated_tank_heat_sources_differ() {
        // Given a storage cylinder fed by a smart pre-heated tank whose heat sources differ
        let project = project(json!({
            "HotWaterSource": {"hw cylinder": tank("StorageTank", &[("immersion", 0.1)])},
            "PreHeatedWaterSource": {
                "preheated tank": tank("SmartHotWaterTank", &[("pv", 0.2), ("booster", 0.6)])
            }
        }));
        // When validation is called, then the pre-heated tank is refused
        let error = validate_smart_hot_water_tank_heater_positions(&project).unwrap_err();
        assert!(error
            .to_string()
            .contains("smart hot water tank in PreHeatedWaterSource 'preheated tank'"));
    }

    #[test]
    fn test_positions_are_compared_exactly() {
        // Given heater positions that differ only in the last digits, which the core compares
        // exactly and so rejects
        let cylinder = tank(
            "SmartHotWaterTank",
            &[("immersion", 0.1), ("booster", 0.1000001)],
        );
        let project = project(json!({"HotWaterSource": {"hw cylinder": cylinder}}));
        // When validation is called, then they are refused here too
        assert!(validate_smart_hot_water_tank_heater_positions(&project).is_err());
    }

    #[test]
    fn test_error_when_smart_tank_has_no_heat_sources() {
        // Given a smart cylinder with an empty set of heat sources, which the schema also refuses
        let cylinder = tank("SmartHotWaterTank", &[]);
        let project = project(json!({"HotWaterSource": {"hw cylinder": cylinder}}));
        // When validation is called
        let error = validate_smart_hot_water_tank_heater_positions(&project).unwrap_err();
        // Then it is refused, as the core requires at least one
        assert_eq!(
            error.to_string(),
            "The smart hot water tank in HotWaterSource has no heat sources, but at least one is required."
        );
    }

    #[test]
    fn test_error_when_smart_pre_heated_tank_omits_heat_sources() {
        // Given a smart pre-heated tank declaring no heat sources, which the schema also refuses
        // by requiring HeatSource
        let project = project(json!({
            "HotWaterSource": {"hw cylinder": tank("StorageTank", &[("immersion", 0.1)])},
            "PreHeatedWaterSource": {"preheated tank": {"type": "SmartHotWaterTank"}}
        }));
        // When validation is called, then it is refused, as the core requires at least one
        let error = validate_smart_hot_water_tank_heater_positions(&project).unwrap_err();
        assert!(error
            .to_string()
            .contains("PreHeatedWaterSource 'preheated tank' has no heat sources"));
    }

    #[test]
    fn test_storage_tank_heat_sources_may_differ() {
        // Given a storage cylinder whose heat sources are at different heights, which the core
        // allows for a storage tank
        let cylinder = tank("StorageTank", &[("immersion", 0.1), ("hp", 0.5)]);
        let project = project(json!({"HotWaterSource": {"hw cylinder": cylinder}}));
        // When validation is called
        // Then no error is raised
        assert!(validate_smart_hot_water_tank_heater_positions(&project).is_ok());
    }

    #[test]
    fn test_ignores_hot_water_sources_that_are_not_tanks() {
        // Given a combi boiler, which has no heat sources
        let project = project(json!({"HotWaterSource": {"hw cylinder": {"type": "CombiBoiler"}}}));
        // When validation is called
        // Then no error is raised
        assert!(validate_smart_hot_water_tank_heater_positions(&project).is_ok());
    }
}
