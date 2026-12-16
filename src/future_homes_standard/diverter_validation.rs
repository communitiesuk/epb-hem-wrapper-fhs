#![allow(dead_code)]

use crate::future_homes_standard::input::{json_error, InputForProcessing};
use anyhow::bail;
use serde_json::Value;

/// Return the name and contents of the tank holding the heat source a diverter charges.
///
/// A diverter raises the temperature of a store by driving an immersion heater sited inside it,
/// so the heat source it names has to be one. A pre-heated tank carries its own heat sources and
/// is searched beside the cylinder.
///
/// Args:
///     input: The dwelling being assessed.
///     heat_source_name: Name the diverter gives for the heat source it charges.
///
/// Returns:
///     The name of the tank holding that heat source, and the tank itself.
///
/// Errors:
///     The name matches no heat source of any tank, or matches one that is not an immersion heater.
pub(crate) fn tank_charged_by_diverter(
    input: &InputForProcessing,
    heat_source_name: &str,
) -> anyhow::Result<(String, Value)> {
    let mut tanks = input.hot_water_source()?.clone();
    if let Some(preheated) = input.preheated_water_source()?.and_then(Value::as_object) {
        tanks.extend(preheated.clone())
    }
    for (tank_name, tank) in tanks {
        let Some(heat_source) = tank
            .get("HeatSource")
            .and_then(|heat_source| heat_source.get(heat_source_name))
        else {
            continue;
        };
        let heat_source_type = heat_source
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| json_error("Heat source 'type' missing or not a string"))?;
        if heat_source_type != "ImmersionHeater" {
            bail!("Diverter heat source '{heat_source_name}' is a {heat_source_type}. A diverter charges an immersion heater, so it must name one.")
        }

        return Ok((tank_name, tank));
    }

    bail!("Diverter heat source '{heat_source_name}' names no heat source of the hot water cylinder or of a pre-heated tank.")
}

/// Validate that each diverter names an immersion heater it can actually charge.
///
/// The core model connects a diverter to a heat source on three conditions: the heat source
/// carries the name the diverter gives, it is an immersion heater, and it draws on the energy
/// supply the diverter itself is declared on. Where any of them fails the input is accepted and
/// the simulation completes, with the surplus generation simply never diverted, so the
/// conditions are checked here instead.
///
/// This runs before the wrapper branches by mode, which is the only place it can: notional and
/// FEE preprocessing remove the diverter, so a check made during a mode's own preprocessing
/// would refuse the input in the actual mode while accepting it in the other three. One input
/// file has to get one verdict.
pub(crate) fn validate_diverter_heat_sources(input: &InputForProcessing) -> anyhow::Result<()> {
    for (supply_name, energy_supply) in input.energy_supplies()? {
        let Some(diverter) = energy_supply.get("diverter") else {
            continue;
        };
        let heat_source_name = diverter
            .get("HeatSource")
            .and_then(Value::as_str)
            .ok_or_else(|| json_error("Diverter 'HeatSource' missing or not a string"))?;
        let (_, tank) = tank_charged_by_diverter(input, heat_source_name)?;
        let heat_source_supply = tank
            .get("HeatSource")
            .and_then(|hs| hs.get(heat_source_name))
            .and_then(|hs| hs.get("EnergySupply"))
            .and_then(Value::as_str)
            .ok_or_else(|| json_error("Tank 'HeatSource' missing or invalid"))?;
        if heat_source_supply != supply_name {
            bail!("The diverter on energy supply '{supply_name}' charges heat source '{heat_source_name}', which draws on energy supply '{heat_source_supply}'. The core model connects a diverter only to a heat source on its own energy supply, so nothing would be diverted.");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::future_homes_standard::input::InputForProcessing;
    use rstest::{fixture, rstest};
    use serde_json::{json, Value};

    #[fixture]
    fn immersion() -> Value {
        json!({
            "type": "ImmersionHeater",
            "power": 3.0,
            "EnergySupply": "mains elec",
            "heater_position": 0.1,
            "thermostat_position": 0.33
        })
    }

    fn tank(heat_sources: Option<Value>) -> Value {
        let mut tank = json!({"type": "StorageTank", "volume": 150.0, "daily_losses": 1.68});
        if let Some(heat_sources) = heat_sources {
            tank["HeatSource"] = heat_sources;
        }

        tank
    }

    /// A dwelling holding the given heat sources, and a diverter per named energy supply.
    /// Two electricity supplies are declared because the schema fixes the name of one of them
    /// only, so a heat source and a diverter can sit on different supplies.
    fn input(
        cylinder_heat_sources: Option<Value>,
        preheated_heat_sources: Option<Value>,
        diverters: Option<&[(&str, &str)]>,
    ) -> InputForProcessing {
        let mut input_json = json!({
            "EnergySupply": {
                "mains elec": {"fuel": "electricity"},
                "pv supply": {"fuel": "electricity"},
            },
            "HotWaterSource": {"hw cylinder": tank(cylinder_heat_sources)},
        });
        if preheated_heat_sources.is_some() {
            input_json["PreHeatedWaterSource"] =
                json!({"preheated tank": tank(preheated_heat_sources)});
        }
        for (supply_name, heat_source_name) in diverters.into_iter().flatten() {
            input_json["EnergySupply"][supply_name]["diverter"] =
                json!({"HeatSource": heat_source_name});
        }

        InputForProcessing { input: input_json }
    }

    mod test_tank_charged_by_diverter {
        use super::*;

        #[rstest]
        fn test_returns_the_cylinder_holding_the_named_immersion_heater(immersion: Value) {
            // Given a cylinder holding the immersion heater a diverter names
            let input = input(json!({"immersion": immersion}).into(), None, None);

            // When the tank is resolved
            let (tank_name, tank) = tank_charged_by_diverter(&input, "immersion").unwrap();

            // Then it is the cylinder
            assert_eq!(tank_name, "hw cylinder");
            assert_eq!(tank, input.input["HotWaterSource"]["hw cylinder"]);
        }

        #[rstest]
        fn test_returns_the_pre_heated_tank_holding_the_named_immersion_heater(immersion: Value) {
            // Given a cylinder with an immersion heater of its own, and the one the diverter names
            // sited in a pre-heated tank
            let input = input(
                json!({"immersion": immersion}).into(),
                json!({"pv immersion": immersion}).into(),
                None,
            );

            // When the tank is resolved
            let (tank_name, tank) = tank_charged_by_diverter(&input, "pv immersion").unwrap();

            // Then it is the pre-heated tank, whose type decides which quantity the diverter's
            // control carries, and which is not always the cylinder's
            assert_eq!(tank_name, "preheated tank");
            assert_eq!(tank, input.input["PreHeatedWaterSource"]["preheated tank"]);
        }

        #[rstest]
        fn test_searches_past_a_tank_holding_no_heat_source(immersion: Value) {
            // Given a cylinder with no heat source at all, which the core allows where a pre-heated
            // source feeds it, and the named immersion heater in the pre-heated tank
            let input = input(None, json!({"pv immersion": immersion}).into(), None);

            // When the tank is resolved
            let (tank_name, _) = tank_charged_by_diverter(&input, "pv immersion").unwrap();

            // Then the cylinder is passed over rather than treated as an error
            assert_eq!(tank_name, "preheated tank");
        }

        #[rstest]
        fn test_error_for_a_heat_source_no_tank_holds(immersion: Value) {
            // Given a diverter naming a heat source that no tank holds, as a mistyped name does
            let input = input(json!({"immersion": immersion}).into(), None, None);

            // When the tank is resolved
            let result = tank_charged_by_diverter(&input, "no such heat source");

            // Then it is refused rather than reaching the core model, which matches the name by
            // equality and silently diverts nothing
            assert_eq!(
                result.unwrap_err().to_string(),
                "Diverter heat source 'no such heat source' names no heat source of the hot water cylinder or of a pre-heated tank."
            );
        }

        #[rstest]
        fn test_error_for_a_heat_source_that_is_not_an_immersion_heater(immersion: Value) {
            // Given a diverter naming the cylinder's wet heat source rather than its immersion heater
            let input = input(
                json!({
                    "immersion": immersion,
                    "boiler": {
                        "type": "HeatSourceWet",
                        "name": "boiler",
                        "heater_position": 0.1,
                        "thermostat_position": 0.33,
                    }
                })
                .into(),
                None,
                None,
            );

            // When the tank is resolved
            let result = tank_charged_by_diverter(&input, "boiler");

            // Then it is refused: the core model connects a diverter to an immersion heater and to
            // nothing else
            assert_eq!(
                result.unwrap_err().to_string(),
                "Diverter heat source 'boiler' is a HeatSourceWet. A diverter charges an immersion heater, so it must name one."
            )
        }
    }

    mod test_validate_diverter_heat_sources {
        use super::*;

        #[rstest]
        fn test_does_not_error_without_a_diverter(immersion: Value) {
            // Given a dwelling with no diverter on any energy supply
            let input = input(json!({"immersion": immersion}).into(), None, None);

            // When validation is called
            let result = validate_diverter_heat_sources(&input);

            // Then no error is raised
            assert!(result.is_ok());
        }

        #[rstest]
        fn test_does_not_error_for_a_diverter_on_its_heat_sources_supply(immersion: Value) {
            // Given a diverter charging an immersion heater drawing on the same energy supply
            let input = input(
                json!({"immersion": immersion}).into(),
                None,
                Some(&[("mains elec", "immersion")]),
            );

            // When validation is called
            let result = validate_diverter_heat_sources(&input);

            // Then no error is raised
            assert!(result.is_ok());
        }

        #[rstest]
        fn test_error_for_a_diverter_on_a_different_supply_from_its_heat_source(immersion: Value) {
            // Given a diverter whose immersion heater draws on the dwelling's other electricity
            // supply, which both the schema and the core's own input model accept
            let input = input(
                json!({"immersion": immersion}).into(),
                None,
                Some(&[("pv supply", "immersion")]),
            );

            // When validation is called
            let result = validate_diverter_heat_sources(&input);

            // Then it is refused naming both supplies. The core model connects the two only where
            // they match, so the simulation would otherwise complete with nothing diverted
            assert_eq!(
                result.unwrap_err().to_string(),
                "The diverter on energy supply 'pv supply' charges heat source 'immersion', which draws on energy supply 'mains elec'. The core model connects a diverter only to a heat source on its own energy supply, so nothing would be diverted."
            )
        }

        #[rstest]
        fn test_error_for_a_diverter_naming_a_heat_source_no_tank_holds(immersion: Value) {
            // Given a diverter naming a heat source that no tank holds
            let input = input(
                json!({"immersion": immersion}).into(),
                None,
                Some(&[("mains elec", "mistyped")]),
            );

            // When validation is called, then the resolution refuses it
            let result = validate_diverter_heat_sources(&input);

            assert!(result
                .unwrap_err()
                .to_string()
                .starts_with("Diverter heat source 'mistyped' names no heat source"));
        }

        #[rstest]
        fn test_checks_the_diverter_on_every_energy_supply(immersion: Value) {
            // Given a sound diverter on one supply and a mismatched one on the next
            let input = input(
                json!({"immersion": immersion, "pv immersion": immersion}).into(),
                None,
                Some(&[("mains elec", "immersion"), ("pv supply", "pv immersion")]),
            );

            // When validation is called
            let result = validate_diverter_heat_sources(&input);

            // Then the second is still refused, the first having been accepted
            assert!(result.unwrap_err().to_string().contains("'pv supply'"));
        }
    }
}
