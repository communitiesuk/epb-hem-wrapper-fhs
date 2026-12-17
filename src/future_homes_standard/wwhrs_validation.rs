use crate::future_homes_standard::input::InputForProcessing;
use anyhow::{anyhow, bail};

/// Validate that each WWHRS used by a shower has the utilisation factor for its configuration.
///
/// The shower declares the configuration and the WWHRS declares its utilisation factors, so the
/// schema cannot express this relationship. Without the factor, the core fails part way through
/// the simulation.
///
/// This runs before the wrapper branches by mode: notional and FEE preprocessing replace or
/// remove the WWHRS, so a later check would refuse the input in the actual modes while accepting
/// it in the others. One input file has to get one verdict.
///
/// Returns an error if a shower names an undeclared WWHRS or its configuration's utilisation
/// factor is missing.
#[allow(unused)]
pub(crate) fn validate_wwhrs_utilisation_factors(input: &InputForProcessing) -> anyhow::Result<()> {
    let wwhrs_systems = input.optional_root_object("WWHRS")?;
    let Some(showers) = input.showers()? else {
        return Ok(());
    };

    for (shower_name, shower) in showers {
        let Some(wwhrs_name) = shower.get("WWHRS").filter(|name| !name.is_null()) else {
            continue;
        };
        let wwhrs_name = wwhrs_name
            .as_str()
            .ok_or_else(|| anyhow!("Shower '{shower_name}' WWHRS is not a string"))?;
        let wwhrs = wwhrs_systems
            .and_then(|systems| systems.get(wwhrs_name))
            .ok_or_else(|| {
                anyhow!("Shower '{shower_name}' names WWHRS '{wwhrs_name}', which is not in WWHRS.")
            })?;

        let configuration = match shower.get("WWHRS_configuration") {
            None => "A",
            Some(configuration) => configuration.as_str().ok_or_else(|| {
                anyhow!("Shower '{shower_name}' WWHRS_configuration is not a string")
            })?,
        };
        let utilisation_factor =
            format!("system_{}_utilisation_factor", configuration.to_lowercase());
        if wwhrs.get(&utilisation_factor).is_none() {
            bail!(
                "Shower '{shower_name}' uses WWHRS '{wwhrs_name}' in configuration {configuration}, so the WWHRS must declare {utilisation_factor}."
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    #[cfg(test)]
    struct JsonProjectBuilder {
        input: Value,
    }
    // Uses builder pattern to construct JSON projects for testing in place of python _project()
    impl JsonProjectBuilder {
        fn new() -> Self {
            Self { input: json!({}) }
        }
        fn build(self) -> InputForProcessing {
            InputForProcessing { input: self.input }
        }
        fn shower(mut self, name: &str, shower: Value) -> Self {
            let mut shower_with_defaults = json!({"type": "MixerShower"});
            shower_with_defaults
                .as_object_mut()
                .unwrap()
                .extend(shower.as_object().unwrap().clone());
            self.input
                .as_object_mut()
                .unwrap()
                .entry("HotWaterDemand")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .unwrap()
                .entry("Shower")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .unwrap()
                .insert(name.to_string(), shower_with_defaults);
            self
        }
        fn wwhrs(mut self, name: &str, wwhrs: Value) -> Self {
            let mut wwhrs_with_defaults = json!({"type": "WWHRS_Instantaneous"});
            wwhrs_with_defaults
                .as_object_mut()
                .unwrap()
                .extend(wwhrs.as_object().unwrap().clone());
            self.input
                .as_object_mut()
                .unwrap()
                .entry("WWHRS")
                .or_insert_with(|| json!({}))
                .as_object_mut()
                .unwrap()
                .insert(name.to_string(), wwhrs_with_defaults);
            self
        }
    }

    #[test]
    fn test_does_not_error_when_the_configuration_factor_is_declared() {
        // Given a shower using a WWHRS that declares its configuration's utilisation factor
        for configuration in ["A", "B", "C"] {
            let project = JsonProjectBuilder::new()
                .shower(
                    "Shower1",
                    json!({
                        "WWHRS": "WWHRS1",
                        "WWHRS_configuration": configuration
                    }),
                )
                .wwhrs(
                    "WWHRS1",
                    json!({
                        format!("system_{}_utilisation_factor", configuration.to_lowercase()): 0.98
                    }),
                )
                .build();
            // When validation is called
            let result = validate_wwhrs_utilisation_factors(&project);
            // Then no error is raised
            assert!(result.is_ok(), "configuration {configuration}");
        }
    }

    #[test]
    fn test_errors_when_the_configuration_factor_is_missing() {
        // Given a shower using a WWHRS that declares only another configuration's factor
        for (configuration, declared) in [("A", "b"), ("B", "c"), ("C", "a")] {
            let project = JsonProjectBuilder::new()
                .shower(
                    "Shower1",
                    json!({
                        "WWHRS": "WWHRS1",
                        "WWHRS_configuration": configuration
                    }),
                )
                .wwhrs(
                    "WWHRS1",
                    json!({
                        format!("system_{declared}_utilisation_factor"): 0.98
                    }),
                )
                .build();
            // When validation is called
            let error = validate_wwhrs_utilisation_factors(&project).unwrap_err();
            // Then an error names the shower, WWHRS and missing factor
            assert_eq!(
                error.to_string(),
                format!(
                    "Shower 'Shower1' uses WWHRS 'WWHRS1' in configuration {configuration}, so the WWHRS must declare system_{}_utilisation_factor.",
                    configuration.to_lowercase()
                )
            );
        }
    }

    #[test]
    fn test_configuration_defaults_to_a() {
        // Given a shower naming a WWHRS without a configuration, which the core treats as A
        let project = JsonProjectBuilder::new()
            .shower("Shower1", json!({"WWHRS": "WWHRS1"}))
            .wwhrs("WWHRS1", json!({"system_b_utilisation_factor": 0.98}))
            .build();
        // When validation is called, the configuration A factor is required
        let error = validate_wwhrs_utilisation_factors(&project).unwrap_err();
        assert!(error
            .to_string()
            .contains("must declare system_a_utilisation_factor"));
    }

    #[test]
    fn test_errors_when_the_named_wwhrs_is_absent() {
        // Given a shower naming a WWHRS that is not declared
        let project = JsonProjectBuilder::new()
            .shower(
                "Shower1",
                json!({
                    "WWHRS": "NoSuchWWHRS",
                    "WWHRS_configuration": "A"
                }),
            )
            .wwhrs("WWHRS1", json!({}))
            .build();
        // When validation is called
        let error = validate_wwhrs_utilisation_factors(&project).unwrap_err();
        // Then it is refused with the name given
        assert_eq!(
            error.to_string(),
            "Shower 'Shower1' names WWHRS 'NoSuchWWHRS', which is not in WWHRS."
        );
    }

    #[test]
    fn test_ignores_showers_without_wwhrs() {
        // Given a shower with no WWHRS, in a dwelling declaring none
        let project = JsonProjectBuilder::new()
            .shower("Shower1", json!({}))
            .build();

        assert!(validate_wwhrs_utilisation_factors(&project).is_ok());
    }

    #[test]
    fn test_ignores_a_dwelling_without_showers() {
        // Given a dwelling whose hot water demand has no showers
        let project = InputForProcessing {
            input: json!({"HotWaterDemand": {"Bath": {}}}),
        };

        assert!(validate_wwhrs_utilisation_factors(&project).is_ok());
    }
}
