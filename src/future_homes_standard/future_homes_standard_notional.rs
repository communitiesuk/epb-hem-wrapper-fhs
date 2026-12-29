use super::future_homes_standard::{
    calc_n_occupants, calc_nbeds, calc_tfa, create_cold_water_feed_temps,
    create_hot_water_use_pattern, create_thermal_penetration, set_temp_internal_static_calcs,
    ENERGY_SUPPLY_NAME_ELECTRICITY, HEATER_POSITION_CYLINDER_DEFAULT, HW_TEMPERATURE,
    LIVING_ROOM_SETPOINT_FHS, REST_OF_DWELLING_SETPOINT_FHS, SIMTIME_END, SIMTIME_START,
    SIMTIME_STEP, THERMOSTAT_POSITION_CYLINDER_DEFAULT,
};
use crate::future_homes_standard::hw_events::STANDARD_BATH_SIZE;
use crate::future_homes_standard::input::{
    json_error, set_window_part_field, window_part_field, InputForProcessing, JsonAccessResult,
    UValueEditableBuildingElement, UValueEditableBuildingElementJsonValue,
};
use crate::future_homes_standard::part_f_validation::part_f::{
    minimum_background_vent_count_continuous, minimum_background_ventilation_area_continuous,
    minimum_whole_dwelling_ventilation_rate_continuous,
};
use crate::future_homes_standard::sleeved_dhn_validation::HeatNetworkType;
use crate::future_homes_standard::ventilation::{
    create_background_vents, create_mechanical_ventilation,
};
use accurate::{sum::Sum2, traits::*};
use anyhow::{anyhow, bail};
use approx::relative_eq;
use home_energy_model::compare_floats::{max_of_2, min_of_2};
use home_energy_model::core::common::WaterSupply;
use home_energy_model::core::energy_supply::energy_supply::EnergySupply;
use home_energy_model::core::energy_supply::energy_supply::EnergySupplyBuilder;
use home_energy_model::core::heating_systems::wwhrs::WwhrsInstantaneous;
use home_energy_model::core::schedule::{expand_events, TypedScheduleEvent};
use home_energy_model::core::simulation_time::SimulationTime;
use home_energy_model::core::simulation_time::Timestep;
use home_energy_model::core::space_heat_demand::building_element::{
    convert_uvalue_to_resistance, pitch_class, HeatFlowDirection,
};
use home_energy_model::core::space_heat_demand::building_element::{R_SE, R_SI_UPWARDS};
use home_energy_model::core::units::{
    convert_profile_to_daily, JOULES_PER_KILOJOULE, JOULES_PER_KILOWATT_HOUR, WATTS_PER_KILOWATT,
};
use home_energy_model::core::water_heat_demand::cold_water_source::ColdWaterSource;
use home_energy_model::core::water_heat_demand::dhw_demand::DomesticHotWaterDemand;
use home_energy_model::core::water_heat_demand::dhw_demand::HotWaterDemandResult;
use home_energy_model::core::water_heat_demand::misc::{water_demand_to_kwh, WaterEventResult};
use home_energy_model::corpus::{calc_htc_hlp, ColdWaterSources, HtcHlpCalculation};
use home_energy_model::corpus::{HotWaterSource, HotWaterSourceBehaviour};
use home_energy_model::input::{
    CustomEnergySourceFactor, EcoDesignController, WaterDistribution, WaterPipework,
    PITCH_LIMIT_HORIZ_CEILING,
};
use home_energy_model::statistics::{np_interp, percentile};
use home_energy_model::{smallvec, ArcStr, ParkingLotMutex, ParkingLotRwLock, SmallVec};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

// Notional external wall U-value (W/m².K), applied to every above-ground opaque wall.
// Below-ground basement walls reuse this via their fabric-equivalent construction resistance.
const NOTIONAL_WALL_U_VALUE: f64 = 0.18;

// How far apart two declared angles may be while still describing one plane (degrees). A window
// and the wall holding it are measured separately, so the same plane reaches the input as values
// differing in their last figure. A degree sits far below the separation between facades, which
// is a right angle in every demonstration dwelling, and far above the precision of a measurement.
const SAME_PLANE_TOLERANCE_DEGREES: f64 = 1.;

const NOTIONAL_WWHRS: &str = "Notional_Inst_WWHRS";
const NOTIONAL_HIU: &str = "notionalHIU";
const NOTIONAL_HP: &str = "notional_HP";
const HEATING_PATTERN: &str = "HeatingPattern_Null";
const NOTIONAL_HEAT_NETWORK_NAME: &str = "_notional_heat_network";

#[derive(Clone, Debug)]
struct MockHotWaterSource;

impl HotWaterSourceBehaviour for MockHotWaterSource {
    fn get_cold_water_source(&self) -> WaterSupply {
        unreachable!()
    }

    fn demand_hot_water(
        &self,
        _usage_events: &[WaterEventResult],
        _simtime: Timestep,
    ) -> anyhow::Result<f64> {
        unreachable!()
    }

    fn get_temp_hot_water(
        &self,
        volume_required: f64,
        _volume_required_already: f64,
        _simtime: Timestep,
    ) -> anyhow::Result<SmallVec<[(f64, f64); 4]>> {
        Ok(smallvec![(HW_TEMPERATURE, volume_required)])
    }
}

/// Apply assumptions and pre-processing steps for the Future Homes Standard Notional building
pub(crate) fn apply_fhs_notional_preprocessing(
    input: &mut InputForProcessing,
    custom_energy_supply_factors: &mut IndexMap<ArcStr, CustomEnergySourceFactor>,
    fhs_fee_assumptions: bool,
) -> anyhow::Result<()> {
    let is_fee = fhs_fee_assumptions;
    // Check if a heat network is present
    let heat_network_type = check_heatnetwork_status(input)?;

    // Determine cold water source
    let cold_water_source = input.cold_water_source_name()?;

    // Determine the TFA
    let total_floor_area = calc_tfa(input)?;

    edit_lighting_efficacy(input)?;
    edit_opaque_adjztu_elements(input)?;
    edit_glazing_for_glazing_limit(input, total_floor_area)?;
    edit_transparent_element(input)?;
    edit_ground_floors(input)?;
    edit_thermal_bridging(input)?;
    edit_party_walls(input)?;

    // modify bath, shower and other dhw characteristics
    edit_bath_shower_other(input)?;

    // add WWHRS if needed (and remove any existing systems)
    remove_wwhrs_if_present(input)?;
    add_wwhrs(input, &cold_water_source, is_fee, heat_network_type)?;

    // remove pv diverter or electric battery if present
    remove_pv_diverter_if_present(input)?;
    remove_electric_battery_if_present(input)?;

    // modify ventilation
    let minimum_air_flow_rate = minimum_whole_dwelling_ventilation_rate_continuous(
        total_floor_area,
        input.number_of_bedrooms()?,
    );
    let minimum_vent_area =
        minimum_background_ventilation_area_continuous(input.number_of_habitable_rooms()?);
    let minimum_vent_count = minimum_background_vent_count_continuous(input.number_of_bedrooms()?);
    edit_infiltration_ventilation(
        input,
        minimum_air_flow_rate,
        minimum_vent_area,
        minimum_vent_count,
    )?;

    // edit space heating system
    edit_space_heating_system(
        input,
        &cold_water_source,
        total_floor_area,
        heat_network_type,
        custom_energy_supply_factors,
        is_fee,
        #[cfg(test)]
        None,
    )?;

    // modify air-conditioning
    edit_space_cool_system(input)?;

    // add solar pv
    add_solar_pv(input, is_fee, total_floor_area)?;

    Ok(())
}

fn check_heatnetwork_status(input: &InputForProcessing) -> anyhow::Result<Option<HeatNetworkType>> {
    Ok(input
        .heat_source_wet()?
        .values()
        .find_map(|source| {
            source
                .get("heat_network_type")
                .map(|v| serde_json::from_value(v.clone()))
        })
        .transpose()?)
}

/// Apply notional lighting efficacy
/// efficacy = 120 lm/W
fn edit_lighting_efficacy(input: &mut InputForProcessing) -> anyhow::Result<()> {
    let notional_lighting_efficacy = 120.0;
    input.set_lighting_efficacy_for_all_zones(notional_lighting_efficacy)?;

    Ok(())
}

/// Apply Notional infiltration specifications
/// Notional pressure test result at 50Pa = 4 m3/h.m2
/// All passive openings count are set to zero
/// Assigns mechanical ventilation (dMEVs) fans so the count follows the
/// Actual dwelling for decentralised systems. For centralised systems
/// there must be one dMEV per wet room with positions assigned to
/// window or wall building elements
/// Create background vent for each window
fn edit_infiltration_ventilation(
    input: &mut InputForProcessing,
    minimum_air_flow_rate: f64,
    minimum_vent_area: f64,
    minimum_vent_count: usize,
) -> anyhow::Result<()> {
    let test_result = 4.;

    let mechanical_ventilation = create_mechanical_ventilation(input, minimum_air_flow_rate)?;
    let background_vents = create_background_vents(input, minimum_vent_area, minimum_vent_count)?;

    let infiltration_ventilation = input.infiltration_ventilation_node_mut()?;

    let leaks = infiltration_ventilation
        .entry("Leaks")
        .or_insert(json!({}))
        .as_object_mut()
        .ok_or(anyhow::anyhow!("Leaks was expected to be an object"))?;
    leaks.insert("test_pressure".into(), json!("Standard"));
    leaks.insert("test_result".into(), json!(test_result));
    infiltration_ventilation.insert("MechanicalVentilation".into(), mechanical_ventilation);
    infiltration_ventilation.insert("Vents".into(), background_vents);

    Ok(())
}

/// Apply notional u-value (W/m2K) to:
///
/// external elements: walls (0.18), doors (1.0), roofs (0.11), exposed floors (0.13)
/// elements adjacent to unheated space: walls (0.18), ceilings (0.11), floors (0.13)
/// to differentiate external doors from walls, user input: is_external_door
fn edit_opaque_adjztu_elements(input: &mut InputForProcessing) -> anyhow::Result<()> {
    let mut opaque_adjztu_building_elements =
        input.all_opaque_and_adjztu_building_elements_mut_u_values()?;

    for mut building_element in opaque_adjztu_building_elements
        .iter_mut()
        .map(|json_map| UValueEditableBuildingElementJsonValue(json_map))
    {
        let pitch_class = pitch_class(building_element.pitch()?);
        match pitch_class {
            HeatFlowDirection::Downwards => {
                building_element.set_u_value(0.13);
            }
            HeatFlowDirection::Upwards => {
                building_element.set_u_value(0.11);
            }
            HeatFlowDirection::Horizontal => {
                building_element.set_u_value(NOTIONAL_WALL_U_VALUE);

                if building_element.is_opaque() {
                    if let Some(true) = building_element.is_external_door() {
                        building_element.set_u_value(1.0);
                    }
                }
            }
        }
        // remove the r_c input if it was there, as engine would prioritise it over u_value
        building_element.remove_thermal_resistance_construction();
    }

    Ok(())
}

/// For any walls of type BuildingElementPartyWall, adjust the party_wall_cavity_type to
/// filled_sealed. The motivation is to ensure that there is no heat loss through party
/// walls in the notional. This ultimately means that actual unsealed/unfilled party walls
/// are penalised in comparison to the notional version of that wall
fn edit_party_walls(input: &mut InputForProcessing) -> anyhow::Result<()> {
    for building_element in input.all_party_wall_building_elements_mut()? {
        building_element.insert("party_wall_cavity_type".into(), "filled_sealed".into());
        // party_wall_lining_type not allowed for filled_sealed
        building_element.shift_remove("party_wall_lining_type");
        // The notional party wall loses no heat, so the whole-element U-value it
        // carries for the compliance report is 0 rather than the actual dwelling's
        // figure, which describes a different wall. Nothing reads the value: it is
        // stripped from every mode in final_preprocessing before anything is written,
        // so this keeps the notional project dict self-consistent rather than
        // changing an output.
        building_element.insert("u_value_whole_wall".into(), 0.into());
    }

    Ok(())
}

/// Apply notional u-value to windows & glazed doors and rooflights
/// for windows and glazed doors
/// u-value is 1.2
/// for rooflights
/// u-value is 1.7
fn edit_transparent_element(input: &mut InputForProcessing) -> anyhow::Result<()> {
    let mut building_elements = input.all_transparent_building_elements_mut()?;

    for mut building_element in building_elements
        .iter_mut()
        .map(|json_map| UValueEditableBuildingElementJsonValue(json_map))
    {
        let pitch_class = pitch_class(building_element.pitch()?);
        match pitch_class {
            HeatFlowDirection::Upwards => {
                // rooflight
                building_element.set_u_value(1.7);
                building_element.remove_thermal_resistance_construction();
            }
            _ => {
                // if it is not a roof light, it is a glazed door or window
                building_element.set_u_value(1.2);
                building_element.remove_thermal_resistance_construction();
            }
        }
    }

    Ok(())
}

///Split windows/rooflights and walls/roofs into dictionaries.
fn split_glazing_and_walls(
    input: &mut InputForProcessing,
) -> anyhow::Result<(IndexMap<ArcStr, Value>, IndexMap<ArcStr, Value>)> {
    let mut windows_rooflight: IndexMap<ArcStr, Value> = Default::default();
    let mut walls_roofs: IndexMap<ArcStr, Value> = Default::default();

    let building_elements = input.all_building_elements()?;

    for (name, building_element) in building_elements {
        match building_element
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
        {
            "BuildingElementTransparent" => {
                windows_rooflight.insert(name.clone(), building_element.to_owned());
            }
            "BuildingElementOpaque" => {
                walls_roofs.insert(name.clone(), building_element.to_owned());
            }
            _ => continue,
        }
    }

    Ok((windows_rooflight, walls_roofs))
}

/// Resize a window/rooflight by a linear factor and scale its openable geometry
/// to match, returning the reduction in glazed area.
///
/// The openable sections shrink with the glazed element: each part's openable area
/// scales with the area (the square of the linear factor), its free area height
/// scales with the linear factor, and its mid-height is repositioned about the
/// (unchanged) sill so the opening stays proportionally placed within the smaller
/// window. This keeps the summed openable area within the resized glazed area.
///
/// The FHS notional methodology does not prescribe how openable geometry is
/// resized; this proportional scaling is a modelling choice made for internal
/// consistency, so the opening stays in proportion to its (resized) window.
///
/// A part's ``mid_height`` is measured relative to the base of the ventilation
/// zone, whereas ``base_height`` is ground-relative; the sill is converted into
/// the zone-relative frame so the opening is repositioned about the correct datum.
fn calculate_area_diff_and_adjust_glazing_area(
    input: &mut InputForProcessing,
    linear_reduction_factor: f64,
    window_rooflight_element: &Value,
    building_element_reference: &str,
    ventilation_zone_base_height: f64,
) -> anyhow::Result<f64> {
    // expected to be passed a transparent building element value
    let height = window_rooflight_element
        .get("height")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("height field not found or not a float"))?;
    let width = window_rooflight_element
        .get("width")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("width field not found or not a float"))?;
    let old_area = height * width;
    let new_height = height * linear_reduction_factor;
    let new_width = width * linear_reduction_factor;

    input.set_numeric_field_for_building_element(
        building_element_reference,
        "height",
        new_height,
    )?;
    input.set_numeric_field_for_building_element(building_element_reference, "width", new_width)?;

    let sill_height = window_rooflight_element
        .get("base_height")
        .and_then(Value::as_f64)
        .ok_or_else(|| anyhow!("base_height field not found or not a float"))?
        - ventilation_zone_base_height;

    for window_part in
        input.window_part_list_for_building_element_mut(building_element_reference)?
    {
        let window_part = window_part
            .as_object_mut()
            .ok_or_else(|| anyhow!("window_part_list item not an object"))?;

        let max_window_open_area = window_part_field(window_part, "max_window_open_area")?;
        set_window_part_field(
            window_part,
            "max_window_open_area",
            max_window_open_area * linear_reduction_factor.powi(2),
        )?;

        let free_area_height = window_part_field(window_part, "free_area_height")?;
        set_window_part_field(
            window_part,
            "free_area_height",
            free_area_height * linear_reduction_factor,
        )?;

        let mid_height = window_part_field(window_part, "mid_height")?;
        set_window_part_field(
            window_part,
            "mid_height",
            sill_height + (mid_height - sill_height) * linear_reduction_factor,
        )?;
    }

    let new_area = new_height * new_width;

    Ok(old_area - new_area)
}

/// Report whether two orientations face the same way, to within the tolerance.
///
/// Orientation runs from 0 to 360, so two values either side of north describe almost the same
/// direction while differing by nearly a full turn. The shorter way round is the one that says
/// how far apart they face.
fn orientations_describe_one_plane(first: f64, second: f64) -> bool {
    let difference = (first - second).abs() % 360.;

    min_of_2(difference, 360. - difference) <= SAME_PLANE_TOLERANCE_DEGREES
}

/// Find all walls/roofs with same orientation and pitch as this window/rooflight.
///
/// The tolerance on pitch applies within a heat flow direction, not across one. The core
/// divides roofs from walls at a pitch of exactly 60 degrees, and the notional dwelling gives
/// each a U-value of its own, so a rooflight just under that boundary and a wall just over it
/// describe different elements however close their pitches are. Matching them would hand the
/// area the glazing limit removes back to an element the window does not sit in.
fn find_walls_roofs_with_same_orientation_and_pitch(
    wall_roofs: &IndexMap<ArcStr, Value>,
    window_rooflight: &Value,
    name: ArcStr,
) -> anyhow::Result<IndexMap<ArcStr, Value>> {
    let orientation = window_rooflight
        .get("orientation360")
        .and_then(Value::as_f64)
        .ok_or_else(|| json_error("Orientation field not found or not a float"))?;
    let pitch = window_rooflight
        .get("pitch")
        .and_then(Value::as_f64)
        .ok_or_else(|| json_error("Pitch field not found or not a float"))?;
    let window_rooflight_pitch_class = pitch_class(pitch);

    let mut same_orientation: IndexMap<ArcStr, Value> = IndexMap::new();

    for (k, v) in wall_roofs {
        let wall_roof_orientation = v
            .get("orientation360")
            .and_then(Value::as_f64)
            .ok_or_else(|| json_error("Orientation field not found or not a float"))?;
        let wall_roof_pitch = v
            .get("pitch")
            .and_then(Value::as_f64)
            .ok_or_else(|| json_error("Pitch field not found or not a float"))?;

        if orientations_describe_one_plane(wall_roof_orientation, orientation)
            && (wall_roof_pitch - pitch).abs() <= SAME_PLANE_TOLERANCE_DEGREES
            && pitch_class(wall_roof_pitch) == window_rooflight_pitch_class
        {
            same_orientation.insert(k.clone(), v.clone());
        }
    }

    if same_orientation.is_empty() {
        bail!(
            "'{name}' faces orientation {orientation} at pitch {pitch}, and no wall or roof \
             faces within {SAME_PLANE_TOLERANCE_DEGREES} degree of it on the same side of \
             the {PITCH_LIMIT_HORIZ_CEILING} degree boundary between roofs and walls. Every \
             window and rooflight sits in a wall or roof, which takes back the area the \
             glazing limit removes from it."
        );
    }

    Ok(same_orientation)
}

/// Return the u-value for an upwards building element, e.g. rooflight, from the
/// thermal resistance of construction
fn convert_upwards_element_resistance_to_u_value(thermal_resistance_construction: f64) -> f64 {
    // Calculate the surface thermal resistance using constants from hem core based on
    // BS EN ISO 13789:2017, Table 8: Conventional surface heat transfer coefficients
    let thermal_resistance_surface = R_SI_UPWARDS + R_SE;
    let thermal_resistance_total = thermal_resistance_construction + thermal_resistance_surface;

    1. / thermal_resistance_total
}

/// Calculate max glazing area fraction for notional building, adjusted for rooflights
fn calc_max_glazing_area_fraction(
    input: &InputForProcessing,
    total_floor_area: f64,
) -> anyhow::Result<f64> {
    let mut total_rooflight_area = 0.0;
    let mut sum_uval_times_area = 0.0;

    for element in input.all_building_elements()?.values() {
        if element
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            != "BuildingElementTransparent"
        {
            continue;
        }
        let pitch = element
            .get("pitch")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("Failed to parse pitch as number"))?;
        if pitch_class(pitch) != HeatFlowDirection::Upwards {
            continue;
        }

        let height = element
            .get("height")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("Failed to parse height as number"))?;
        let width = element
            .get("width")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("Failed to parse width as number"))?;
        let u_value: Option<f64> = element.get("u_value").and_then(Value::as_f64);

        let rooflight_area = height * width;
        total_rooflight_area += rooflight_area;
        let u_value = match u_value {
            Some(u_value) => u_value,
            _ => {
                let thermal_resistance_construction = element
                    .get("thermal_resistance_construction")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| {
                        anyhow!("Failed to parse thermal_resistance_construction as number")
                    })?;
                convert_upwards_element_resistance_to_u_value(thermal_resistance_construction)
            }
        };

        sum_uval_times_area += rooflight_area * u_value;
    }

    let rooflight_correction_factor = if relative_eq!(
        total_rooflight_area,
        0.,
        epsilon = 1e-10,
        max_relative = 1e-9
    ) {
        0.0
    } else {
        let average_rooflight_uval = sum_uval_times_area / total_rooflight_area;
        let rooflight_proportion = total_rooflight_area / total_floor_area;
        (rooflight_proportion * (average_rooflight_uval - 1.2) / 1.2).max(0.0)
    };

    Ok(0.25 - rooflight_correction_factor)
}

/// Resize window/rooflight and wall/roofs to meet glazing limits
fn edit_glazing_for_glazing_limit(
    input: &mut InputForProcessing,
    total_floor_area: f64,
) -> anyhow::Result<()> {
    let mut area_sum = Sum2::zero();
    for el in input.all_transparent_building_elements()? {
        let height = el
            .get("height")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("Failed to parse height as number"))?;
        let width = el
            .get("width")
            .and_then(Value::as_f64)
            .ok_or_else(|| anyhow!("Failed to parse width as number"))?;

        area_sum += height * width
    }
    let total_glazing_area = area_sum.sum();

    let max_glazing_area_fraction = calc_max_glazing_area_fraction(input, total_floor_area)?;
    let max_glazing_area = max_glazing_area_fraction * total_floor_area;

    let (windows_rooflight, mut walls_roofs) = split_glazing_and_walls(input)?;
    let ventilation_zone_base_height = input.ventilation_zone_base_height()?;

    if total_glazing_area > max_glazing_area {
        let linear_reduction_factor = (max_glazing_area / total_glazing_area).sqrt();
        // TODO: deal with case where linear_reduction_factor is NaN (sqrt() is NaN if called on a
        //       negative number, max_glazing_area could come back as a negative number from calc_max_glazing_area_fraction
        //       To do this, we may need to capture a sample input that induces this to happen in the Python, and request
        //       upstream for how to deal with this.

        for (name, window_rooflight) in windows_rooflight {
            let area_diff = calculate_area_diff_and_adjust_glazing_area(
                input,
                linear_reduction_factor,
                &window_rooflight,
                &name,
                ventilation_zone_base_height,
            )?;

            let same_orientation = find_walls_roofs_with_same_orientation_and_pitch(
                &walls_roofs,
                &window_rooflight,
                name,
            )?;

            let mut area_sum = Sum2::zero();
            for wall_roof in same_orientation.values() {
                let area = wall_roof
                    .get("area")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| anyhow!("Failed to parse area as number"))?;

                area_sum += area
            }
            let wall_roof_area_total = area_sum.sum();

            for (wall_roof_ref, wall_roof_val) in same_orientation {
                if let Some(area) = wall_roof_val.get("area").and_then(Value::as_f64) {
                    let wall_roof_prop = area / wall_roof_area_total;
                    let new_area = area + area_diff * wall_roof_prop;

                    input.set_numeric_field_for_building_element(
                        &wall_roof_ref,
                        "area",
                        new_area,
                    )?;

                    if let Some(area) = walls_roofs
                        .get_mut(wall_roof_ref.as_str())
                        .and_then(|el| el.get_mut("area"))
                    {
                        *area = Value::from(new_area);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Apply notional building ground specifications
/// u-value = 0.13 W/m2.K
/// thermal resistance of the floor construction,excluding the ground = 6.12 m2.K/W
/// linear thermal transmittance, psi_wall_floor_junc = 0.16 W/m.K
///
/// For basement floor types, the basement walls are held to the same construction
/// standard as every other notional external wall. Following BS EN ISO 13370 section
/// 7.3.3, a below-ground wall is specified by its construction resistance and the
/// surrounding-soil resistance is added by the engine from the basement depth, so the
/// wall's construction resistance is set to the fabric equivalent of the notional
/// external wall rather than to a U-value. The above-ground portion of an
/// unheated-basement wall is an ordinary external wall and takes the notional wall
/// U-value directly. Basement geometry (depth, wall height) is left at the actual
/// dwelling's values so the soil benefit applies equally to actual and notional.
pub(crate) fn edit_ground_floors(input: &mut InputForProcessing) -> anyhow::Result<()> {
    // Construction resistance (excluding surface resistances) of the notional external
    // wall, i.e. the fabric equivalent of a notional_wall_u_value wall above ground.
    // Vertical walls have a pitch of 90 degrees.
    let thermal_resist_walls_base_notional =
        convert_uvalue_to_resistance(NOTIONAL_WALL_U_VALUE, 90.);

    for building_element in input.all_ground_building_elements_mut()? {
        building_element.insert("u_value".into(), 0.13.into());
        building_element.insert("thermal_resistance_floor_construction".into(), 6.12.into());
        building_element.insert("psi_wall_floor_junc".into(), 0.16.into());

        let floor_type = building_element
            .get("floor_type")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("missing floor_type on ground building element"))?;

        let is_basement = matches!(floor_type, "Heated_basement" | "Unheated_basement");
        let is_unheated_basement = matches!(floor_type, "Unheated_basement");
        if is_basement {
            building_element.insert(
                "thermal_resist_walls_base".into(),
                thermal_resist_walls_base_notional.into(),
            );
            // The wall this describes has just been given the notional construction,
            // so a U-value declared for the actual dwelling's wall no longer describes
            // it. Nothing derives a notional one: the compliance report reads the
            // assessor's input, and the notional is not assessed against it.
            building_element.remove("u_value_basement_wall");
        }
        if is_unheated_basement {
            building_element.insert("thermal_transm_walls".into(), NOTIONAL_WALL_U_VALUE.into());
        }

        // The notional building has fixed air bricks, whatever the actual dwelling
        // has. This edits the actual dwelling's elements in place, so the smart air
        // brick inputs have to be removed rather than simply not set: the flag, and
        // the airtightness-test state, which the core requires to be absent without a
        // control. The control itself cannot be present at this point, since the
        // schema rejects it as an input and the wrapper attaches it later, in
        // final_preprocessing; it is removed anyway so that reordering the two cannot
        // leave the notional referencing a smart air brick schedule.
        building_element.remove("smart_air_bricks");
        building_element.remove("Control_smart_air_brick");
        building_element.remove("vents_open_during_airtightness_test");
    }

    Ok(())
}

/// The notional building must follow the same thermal bridges as specified in
/// SAP 10.3 Table R2
///
/// TODO (from Python) - how to deal with ThermalBridging when lengths are not specified?
pub(crate) fn edit_thermal_bridging(input: &mut InputForProcessing) -> anyhow::Result<()> {
    let mut thermal_bridging_elements = input.all_thermal_bridging_elements()?;

    for element in thermal_bridging_elements
        .iter_mut()
        .flat_map(|group| group.values_mut())
        .filter_map(|bridging| bridging.as_object_mut())
    {
        let bridge_type: String = element
            .get("type")
            .and_then(|bridge_type| bridge_type.as_str())
            .ok_or_else(|| anyhow!("Thermal bridging type was expected to be set."))?
            .into();
        match bridge_type.as_str() {
            "ThermalBridgePoint" => {
                element.insert("heat_transfer_coeff".into(), json!(0.));
            }
            "ThermalBridgeLinear" => {
                let junction_type = element.get("junction_type")
                    .and_then(|junc| junc.as_str())
                    .filter(|&junc| TABLE_R2.contains_key(junc))
                    .ok_or_else(|| anyhow!("Thermal bridging junction type was expected to be set and one of the values in SAP10.2 Table R2."))?;
                element.insert(
                    "linear_thermal_transmittance".into(),
                    json!(TABLE_R2[junction_type]),
                );
            }
            unknown_type => bail!(
                "Thermal bridging type was expected to be set and either ThermalBridgePoint or ThermalBridgeLinear was expected, but {unknown_type} was found."
            ),
        }
    }

    Ok(())
}

/// Table R2 from SAP10.2
static TABLE_R2: LazyLock<HashMap<&'static str, f64>> = LazyLock::new(|| {
    HashMap::from([
        ("E1", 0.05),
        ("E2", 0.05),
        ("E3", 0.05),
        ("E4", 0.05),
        ("E5", 0.16),
        ("E19", 0.07),
        ("E20", 0.32),
        ("E21", 0.32),
        ("E22", 0.07),
        ("E6", 0.),
        ("E7", 0.07),
        ("E8", 0.),
        ("E9", 0.02),
        ("E23", 0.02),
        ("E10", 0.06),
        ("E24", 0.24),
        ("E11", 0.04),
        ("E12", 0.06),
        ("E13", 0.08),
        ("E14", 0.08),
        ("E15", 0.56),
        ("E16", 0.09),
        ("E17", -0.09),
        ("E18", 0.06),
        ("E25", 0.06),
        ("P1", 0.08),
        ("P6", 0.07),
        ("P2", 0.),
        ("P3", 0.),
        ("P7", 0.16),
        ("P8", 0.24),
        ("P4", 0.12),
        ("P5", 0.08),
        ("R1", 0.08),
        ("R2", 0.06),
        ("R3", 0.08),
        ("R4", 0.08),
        ("R5", 0.04),
        ("R6", 0.06),
        ("R7", 0.04),
        ("R8", 0.06),
        ("R9", 0.04),
        ("R10", 0.08),
        ("R11", 0.08),
    ])
});

///  Apply heat network settings to notional building calculation
fn edit_add_heatnetwork_heating(
    input: &mut InputForProcessing,
    cold_water_source: &str,
    custom_energy_supply_factors: &mut IndexMap<ArcStr, CustomEnergySourceFactor>,
    is_communal: bool,
) -> anyhow::Result<()> {
    let build_type = input.build_type()?;
    // Building-level distribution losses are the daily pipework heat loss within
    // an apartment block up to the dwelling boundary, so they apply to flats
    // only. 62 is the notional flat value; houses have no such losses.
    let building_level_distribution_losses = match build_type.as_str() {
        "flat" => 62.,
        "house" => 0.,
        other => bail!("Unrecognised build_type: {other}"),
    };

    let notional_heat_network = json!(
     {
        NOTIONAL_HIU: {
            "type": "HIU",
            "EnergySupply": NOTIONAL_HEAT_NETWORK_NAME,
            "power_max": 45,
            "HIU_daily_loss": 0.8,
            "building_level_distribution_losses": building_level_distribution_losses,
        }
    });
    input.set_heat_source_wet(notional_heat_network)?;

    let notional_hot_water_source = json!({
        "hw cylinder": {
            "type": "HIU",
            "ColdWaterSource": cold_water_source,
            "HeatSourceWet": NOTIONAL_HIU,
            }
    });
    input.set_hot_water_source(notional_hot_water_source)?;

    // Remove any PreHeatedWaterSource (if present) used by the actual building's
    // original "hw cylinder" HotWaterSource
    input.remove_preheated_water_sources()?;

    // condense the custom supply factors down to just a notional heat pump with either:
    // Communal: A standardised set of factors
    // Sleeved: The actual set of factors averaged across all actual custom fuels
    *custom_energy_supply_factors = if is_communal {
        [(
            NOTIONAL_HEAT_NETWORK_NAME.into(),
            CustomEnergySourceFactor {
                emissions_factor_kg_co2e_k_wh: 0.033,
                emissions_factor_kg_co2e_k_wh_including_out_of_scope_emissions: 0.033,
                primary_energy_factor_k_wh_k_wh_delivered: 0.75,
            },
        )]
    } else {
        let length = custom_energy_supply_factors.len() as f64;
        let mut emissions_sum = Sum2::zero();
        let mut out_of_scope_sum = Sum2::zero();
        let mut primary_energy_sum = Sum2::zero();

        for factor in custom_energy_supply_factors.values() {
            emissions_sum += factor.emissions_factor_kg_co2e_k_wh;
            out_of_scope_sum +=
                factor.emissions_factor_kg_co2e_k_wh_including_out_of_scope_emissions;
            primary_energy_sum += factor.primary_energy_factor_k_wh_k_wh_delivered;
        }

        [(
            NOTIONAL_HEAT_NETWORK_NAME.into(),
            CustomEnergySourceFactor {
                emissions_factor_kg_co2e_k_wh: emissions_sum.sum() / length,
                emissions_factor_kg_co2e_k_wh_including_out_of_scope_emissions: out_of_scope_sum
                    .sum()
                    / length,
                primary_energy_factor_k_wh_k_wh_delivered: primary_energy_sum.sum() / length,
            },
        )]
    }
    .into();

    let heat_network_fuel_data = json!({
        "fuel": "custom",
        "is_export_capable": false,
    });

    // remove any other custom energy supplies and add the new notional supply
    input.remove_custom_energy_supplies()?;
    input.add_energy_supply_for_key(NOTIONAL_HEAT_NETWORK_NAME, heat_network_fuel_data)?;

    Ok(())
}

/// Apply heatpump heating to notional building calculation
fn edit_add_heatpump_heating(
    input: &mut InputForProcessing,
    design_capacity_overall: f64,
) -> anyhow::Result<()> {
    let factors_35 = IndexMap::from([
        ("A", 1.00),
        ("B", 0.62),
        ("C", 0.55),
        ("D", 0.47),
        ("F", 1.05),
    ]);
    let factors_55 = IndexMap::from([
        ("A", 0.99),
        ("B", 0.60),
        ("C", 0.49),
        ("D", 0.51),
        ("F", 1.03),
    ]);

    let mut capacity_results_dict_35: IndexMap<&str, f64> = Default::default();
    for (record, factor) in factors_35 {
        let value = round_by_precision(factor * design_capacity_overall, 1e3);
        capacity_results_dict_35.insert(record, value);
    }

    let mut capacity_results_dict_55: IndexMap<&str, f64> = Default::default();
    for (record, factor) in factors_55 {
        let value = round_by_precision(factor * design_capacity_overall, 1e3);
        capacity_results_dict_55.insert(record, value);
    }

    let notional_hp = serde_json::from_value(json!(
     {
        NOTIONAL_HP: {
            "EnergySupply": "mains elec",
            "backup_ctrl_type": "TopUp",
            "min_modulation_rate_35": 0.4,
            "min_modulation_rate_55": 0.4,
            "min_temp_diff_flow_return_for_hp_to_operate": 0,
            "modulating_control": true,
            "power_crankcase_heater": 0.01,
            "power_heating_circ_pump": capacity_results_dict_55["F"] * 0.003,
            "power_max_backup": 3,
            "power_off": 0,
            "power_source_circ_pump": 0.01,
            "power_standby": 0.01,
            "sink_type": "Water",
            "source_type": "OutsideAir",
            "temp_lower_operating_limit": -10,
            "temp_return_feed_max": 60,
            "test_data_EN14825": [
                {
                    "capacity": capacity_results_dict_35["A"],
                    "cop": 2.79,
                    "design_flow_temp": 35,
                    "temp_outlet": 34,
                    "temp_source": -7,
                    "temp_test": -7,
                    "test_letter": "A"
                },
                {
                    "capacity": capacity_results_dict_35["B"],
                    "cop": 4.29,
                    "design_flow_temp": 35,
                    "temp_outlet": 30,
                    "temp_source": 2,
                    "temp_test": 2,
                    "test_letter": "B"
                },
                {
                    "capacity": capacity_results_dict_35["C"],
                    "cop": 5.91,
                    "design_flow_temp": 35,
                    "temp_outlet": 27,
                    "temp_source": 7,
                    "temp_test": 7,
                    "test_letter": "C"
                },
                {
                    "capacity": capacity_results_dict_35["D"],
                    "cop": 8.02,
                    "design_flow_temp": 35,
                    "temp_outlet": 24,
                    "temp_source": 12,
                    "temp_test": 12,
                    "test_letter": "D"
                },
                {
                    "capacity": capacity_results_dict_35["F"],
                    "cop": 2.49,
                    "design_flow_temp": 35,
                    "temp_outlet": 35,
                    "temp_source": -10,
                    "temp_test": -10,
                    "test_letter": "F"
                },
                {
                    "capacity": capacity_results_dict_55["A"],
                    "cop": 2.03,
                    "design_flow_temp": 55,
                    "temp_outlet": 52,
                    "temp_source": -7,
                    "temp_test": -7,
                    "test_letter": "A"
                },
                {
                    "capacity": capacity_results_dict_55["B"],
                    "cop": 3.12,
                    "design_flow_temp": 55,
                    "temp_outlet": 42,
                    "temp_source": 2,
                    "temp_test": 2,
                    "test_letter": "B"
                },
                {
                    "capacity": capacity_results_dict_55["C"],
                    "cop": 4.41,
                    "design_flow_temp": 55,
                    "temp_outlet": 36,
                    "temp_source": 7,
                    "temp_test": 7,
                    "test_letter": "C"
                },
                {
                    "capacity": capacity_results_dict_55["D"],
                    "cop": 6.30,
                    "design_flow_temp": 55,
                    "temp_outlet": 30,
                    "temp_source": 12,
                    "temp_test": 12,
                    "test_letter": "D"
                },
                {
                    "capacity": capacity_results_dict_55["F"],
                    "cop": 1.87,
                    "design_flow_temp": 55,
                    "temp_outlet": 55,
                    "temp_source": -10,
                    "temp_test": -10,
                    "test_letter": "F"
                }
            ],
            "time_constant_onoff_operation": 120,
            "time_delay_backup": 1,
            "type": "HeatPump",
            "var_flow_temp_ctrl_during_test": true
        }
    }))?;

    input.set_heat_source_wet(notional_hp)?;
    Ok(())
}

fn replace_space_heating_system(
    input: &mut InputForProcessing,
    design_capacity: &IndexMap<ArcStr, f64>,
    design_flow_temp: f64,
    design_flow_rate: f64,
    temp_diff_emit_dsgn: f64,
    heat_source_name: &str,
    eco_design_controller: &EcoDesignController,
) -> anyhow::Result<()> {
    let n = 1.34;
    let c_per_rad = 1.89 / 50_f64.powf(n);
    let setpoint_for_sizing = LIVING_ROOM_SETPOINT_FHS.max(REST_OF_DWELLING_SETPOINT_FHS);
    let power_output_per_rad = c_per_rad * (design_flow_temp - setpoint_for_sizing).powf(n);
    // thermal mass specified in kJ/K but required in kWh/K
    let thermal_mass_per_rad = 51.8 * JOULES_PER_KILOJOULE as f64 / JOULES_PER_KILOWATT_HOUR as f64;
    // Initialise space heating system in input
    input.remove_space_heat_systems()?;

    for zone_name in input.zone_keys()?.iter() {
        // Calculate number of radiators
        let emitter_cap = *design_capacity
            .get(zone_name)
            .ok_or_else(|| anyhow!("Zone {} not found in design capacity", zone_name))?;
        let number_of_rads = (emitter_cap / power_output_per_rad).ceil();
        // Calculate c and thermal mass
        let c = number_of_rads * c_per_rad;
        let thermal_mass = number_of_rads * thermal_mass_per_rad;
        // Create notional SpaceHeatSystem for the zone
        let zone_space_heat_system_name = format!("{zone_name}_SpaceHeatSystem_Notional");
        input.set_space_heat_system_for_key(&zone_space_heat_system_name, json!({
            "type": "WetDistribution",
            "thermal_mass": thermal_mass,
            "emitters": [{"wet_emitter_type": "radiator", "frac_convective": 0.7, "c": c, "n": n}],
            "temp_diff_emit_dsgn": temp_diff_emit_dsgn,
            "variable_flow": false,
            "HeatSource": {"name": heat_source_name},
            "ecodesign_controller": eco_design_controller,
            "Control": HEATING_PATTERN,
            "design_flow_temp": design_flow_temp,
            "design_flow_rate": design_flow_rate,
            "Zone": zone_name,
            "pipework": [],
        }))?;
        input.set_space_heat_system_for_zone(zone_name, &zone_space_heat_system_name)?;
    }

    Ok(())
}

fn edit_bath_shower_other(input: &mut InputForProcessing) -> anyhow::Result<()> {
    // Bath - standardize flowrate and size
    let notional_bath_flowrate = 12.0; // l/min
    if let Some(baths) = input.baths_mut()? {
        for bath in baths.values_mut() {
            bath.as_object_mut()
                .ok_or_else(|| json_error("Bath was not an object"))?
                .extend([
                    ("flowrate".into(), notional_bath_flowrate.into()),
                    ("size".into(), STANDARD_BATH_SIZE.into()),
                ]);
        }
    };

    // Shower - convert InstantElecShowers to MixerShowers, and standardize flowrate
    let notional_shower_flowrate = 8.; // l/min
    if let Some(shower_values) = input.shower_values_mut()? {
        for shower in shower_values {
            let shower = shower
                .as_object_mut()
                .ok_or_else(|| json_error("Shower was not an object"))?;

            if shower
                .get("type")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t == "InstantElecShower")
            {
                shower.shift_remove("rated_power");
                shower.shift_remove("EnergySupply");
                shower.insert("type".into(), "MixerShower".into());
            }

            shower.insert("flowrate".into(), notional_shower_flowrate.into());
        }
    }

    // Other - standardize flowrate
    let notional_other_flowrate = 6.0; // l/min
    if let Some(other_water_uses) = input.other_water_uses_mut()? {
        for other in other_water_uses.values_mut() {
            other
                .as_object_mut()
                .ok_or_else(|| json_error("Other water use was not an object"))?
                .insert("flowrate".into(), notional_other_flowrate.into());
        }
    }

    Ok(())
}

fn remove_wwhrs_if_present(input: &mut InputForProcessing) -> anyhow::Result<()> {
    if input.wwhrs()?.is_some() {
        input.remove_wwhrs()?;
    }
    // Remove WWHRS config from any MixerShowers, if present
    for shower in input.shower_values_mut()?.iter_mut().flatten() {
        let shower = shower
            .as_object_mut()
            .ok_or_else(|| json_error("Shower was not an object"))?;
        if shower
            .get("type")
            .and_then(|t| t.as_str())
            .is_some_and(|t| t == "MixerShower")
        {
            shower.remove("WWHRS");
            shower.remove("WWHRS_configuration");
        }
    }

    Ok(())
}

fn add_wwhrs(
    input: &mut InputForProcessing,
    cold_water_source_type: &str,
    is_fee: bool,
    heat_network_type: Option<HeatNetworkType>,
) -> anyhow::Result<()> {
    let storeys_in_dwelling = input.storeys_in_dwelling()?;

    // add WWHRS if more than 1 storey in dwelling, not FEE, and not a heat network type that
    // uses a HIU in the notional building (sleeved DHN and communal). Unsleeved DHN uses a heat
    // pump in the notional building, so WWHRS still applies.
    let sleeved_dhn_or_communal = matches!(
        heat_network_type,
        Some(HeatNetworkType::SleevedDhn | HeatNetworkType::Communal)
    );
    if storeys_in_dwelling > 1 && !is_fee && !sleeved_dhn_or_communal {
        input.register_wwhrs_name_on_showers(NOTIONAL_WWHRS, "B")?;

        input.set_wwhrs(json!({
            NOTIONAL_WWHRS: {
                "ColdWaterSource": cold_water_source_type,
                "system_b_efficiencies": [50, 50],
                "flow_rates": [0.1, 100],
                "type": "WWHRS_Instantaneous",
                "system_b_utilisation_factor": 0.98,
                "system_a_efficiencies": [50, 50],
                "system_a_utilisation_factor": 0.98,
            }
        }))?;
    }

    Ok(())
}

fn calculate_daily_losses(cylinder_vol: f64) -> f64 {
    const CYLINDER_LOSS: f64 = 0.005;
    const FACTORY_INSULATED_THICKNESS_COEFF: f64 = 0.55;
    const THICKNESS: f64 = 120.; // mm

    // calculate cylinder factor insulated factor
    let cylinder_heat_loss_factor =
        CYLINDER_LOSS + FACTORY_INSULATED_THICKNESS_COEFF / (THICKNESS + 4.0);

    // calculate volume factor
    let vol_factor = (120. / cylinder_vol).powf(1. / 3.);

    // Temperature factor
    let temp_factor = 0.6 * 0.9;

    // Calculate daily losses
    cylinder_heat_loss_factor * vol_factor * temp_factor * cylinder_vol
}

fn calc_daily_hw_demand(
    input: &mut InputForProcessing,
    total_floor_area: f64,
    cold_water_source_key: &str,
) -> anyhow::Result<Vec<f64>> {
    // create SimulationTime
    let simtime = SimulationTime::new(SIMTIME_START, SIMTIME_END, SIMTIME_STEP);

    // create ColdWaterSource
    let cold_water_feed_temps = create_cold_water_feed_temps(input)?;
    let cold_water_sources: ColdWaterSources = input
        .cold_water_source()?
        .iter()
        .map(|(key, source)| {
            let key: Arc<str> = Arc::from(key.to_owned());
            (
                key.as_ref().into(),
                Arc::from(ColdWaterSource::new(
                    source.temperatures.clone(),
                    source.start_day,
                    source.time_series_step,
                )),
            )
        })
        .collect();

    let wwhrs: IndexMap<String, Arc<ParkingLotMutex<WwhrsInstantaneous>>> = if let Some(
        waste_water_heat_recovery,
    ) = input.wwhrs()?
    {
        let notional_wwhrs = waste_water_heat_recovery.get(NOTIONAL_WWHRS).ok_or_else(|| anyhow!("A {} entry for WWHRS was expected to have been set in the FHS Notional wrapper.", NOTIONAL_WWHRS))?;
        [(
            NOTIONAL_WWHRS.to_string(),
            Arc::new(ParkingLotMutex::new(WwhrsInstantaneous::new(
                notional_wwhrs.flow_rates.clone(),
                notional_wwhrs.system_a_efficiencies.clone(),
                cold_water_sources
                    .get(notional_wwhrs.cold_water_source.as_str())
                    .ok_or_else(|| {
                        anyhow!(
                            "A cold water source could not be found with the type '{:?}'.",
                            notional_wwhrs.cold_water_source
                        )
                    })?
                    .clone(),
                notional_wwhrs.system_a_utilisation_factor,
                notional_wwhrs.system_b_efficiencies.clone(),
                notional_wwhrs.system_b_utilisation_factor,
                None,
                None,
                None,
                None,
            )?)),
        )]
        .into()
    } else {
        Default::default()
    };

    let nbeds = calc_nbeds(input)?;
    let number_of_occupants = calc_n_occupants(total_floor_area, nbeds)?;
    // Builds input["Events"], which the map below reads: Events is not an input
    create_hot_water_use_pattern(
        input,
        total_floor_area,
        number_of_occupants,
        &cold_water_feed_temps,
    )?;
    let sim_timestep = simtime.step;
    let total_timesteps = simtime.total_steps();
    let event_types_names_list: Vec<(&str, &str)> = ["Shower", "Bath", "Other"]
        .into_iter()
        .filter_map(|event_type| {
            input
                .hot_water_demand()
                .ok()
                .and_then(|demand| demand.get(event_type))
                .and_then(|events| events.as_object())
                .map(move |events| events.keys().map(move |key| (event_type, key.as_str())))
        })
        .flatten()
        .collect();

    // Initialize a single schedule dictionary
    let mut event_schedules: Vec<Option<Vec<TypedScheduleEvent>>> = vec![None; total_timesteps];

    // Populate the event_schedules dictionary using the modified expand_events function
    for (event_type, event_name) in event_types_names_list {
        let event_data = input.water_heating_event_by_type_and_name(event_type, event_name)?.ok_or_else(|| anyhow!("FHS Notional wrapper expected water heating events with type '{event_type}' and name '{event_name}'"))?.iter().map(Into::into).collect::<Vec<_>>();
        event_schedules = expand_events(
            event_data,
            sim_timestep,
            total_timesteps,
            event_name,
            serde_json::from_value(json!(event_type))?,
            event_schedules,
            None,
        )?;
    }

    // Mock hot water source which returns the same temperature at every timestep
    let mock_hw_source: IndexMap<_, _> = IndexMap::from_iter([(
        "hw cylinder".into(),
        HotWaterSource::Wildcard(Arc::new(MockHotWaterSource)),
    )]);
    let energy_supply: Arc<ParkingLotRwLock<EnergySupply>> = {
        let electricity_supply = input.energy_supply_by_key(ENERGY_SUPPLY_NAME_ELECTRICITY)?;
        Arc::new(ParkingLotRwLock::new(EnergySupplyBuilder::new(
            serde_json::from_value(electricity_supply.and_then(|map| map.get("fuel")).ok_or_else(|| anyhow!("FHS Notional wrapper expected existence of energy supply with key '{ENERGY_SUPPLY_NAME_ELECTRICITY}'"))?.to_owned())?,
            simtime.total_steps(),
        ).with_export_capable(electricity_supply.is_some_and(|map| map.get("is_export_capable").and_then(|v| v.as_bool()).unwrap_or(true))).build()?))
    };

    let dhw_demand = DomesticHotWaterDemand::new(
        &input
            .showers()?
            .map(|showers| {
                // we need to remove allow_low_flowrate from all the showers so they can be turned into HEM inputs
                let mut showers = showers.clone();
                for shower in showers.values_mut().filter_map(Value::as_object_mut) {
                    shower.remove("allow_low_flowrate");
                }
                serde_json::from_value(json!(showers))
            })
            .transpose()?
            .unwrap_or_default(),
        &input
            .baths()?
            .map(|baths| serde_json::from_value(json!(baths)))
            .transpose()?
            .unwrap_or_default(),
        &input
            .other_water_uses()?
            .map(|other_water_uses| serde_json::from_value(json!(other_water_uses)))
            .transpose()?
            .unwrap_or_default(),
        &input
            .water_distribution()?
            .unwrap_or(WaterDistribution::List(vec![])),
        &cold_water_sources,
        &wwhrs
            .iter()
            .map(|(key, value)| (key.into(), value.clone()))
            .collect(),
        &IndexMap::from([("_unmet_demand".into(), energy_supply)]),
        event_schedules,
        mock_hw_source,
        Default::default(),
    )?;

    // For each timestep, calculate HW draw
    let total_steps = simtime.total_steps();
    let mut hw_energy_demand = vec![0.0; total_steps];
    for (t_idx, t_it) in simtime.iter().enumerate() {
        let HotWaterDemandResult { hw_demand_vol, .. } = dhw_demand.hot_water_demand(t_it)?;

        // Convert from litres to kWh
        let cold_water_temperature =
            cold_water_sources[cold_water_source_key].get_temp_cold_water(0.0, t_it);
        hw_energy_demand[t_idx] = water_demand_to_kwh(
            hw_demand_vol["hw cylinder"],
            HW_TEMPERATURE,
            cold_water_temperature[0].0,
        );
    }

    Ok(convert_profile_to_daily(&hw_energy_demand, simtime.step))
}

fn edit_storagetank(
    input: &mut InputForProcessing,
    cold_water_source_type: &str,
    total_floor_area: f64,
) -> anyhow::Result<()> {
    let cylinder_vol = match input.hot_water_cylinder_volume()? {
        Some(volume) => volume,
        None => {
            let daily_hwd = calc_daily_hw_demand(input, total_floor_area, cold_water_source_type)?;
            calculate_cylinder_volume(daily_hwd)
        }
    };

    // Calculate daily losses
    let daily_losses = calculate_daily_losses(cylinder_vol);

    // Modify primary pipework characteristics
    let primary_pipework = edit_primary_pipework(input)?;

    // Modify cylinder characteristics
    input.set_hot_water_cylinder(json!({
        "ColdWaterSource": cold_water_source_type,
            "HeatSource": {
                NOTIONAL_HP: {
                    "heater_position": HEATER_POSITION_CYLINDER_DEFAULT,
                    "name": NOTIONAL_HP,
                    "thermostat_position": THERMOSTAT_POSITION_CYLINDER_DEFAULT,
                    "type": "HeatSourceWet"
                }
            },
            "daily_losses": daily_losses,
            "type": "StorageTank",
            "volume": cylinder_vol,
            "primary_pipework": primary_pipework
    }))?;

    // Remove any PreHeatedWaterSource (if present) used by the actual building's
    // original "hw cylinder" HotWaterSource
    input.remove_preheated_water_sources()?;

    Ok(())
}

fn edit_primary_pipework(input: &InputForProcessing) -> anyhow::Result<Vec<WaterPipework>> {
    // Define minimum values
    let internal_diameter_mm_min = 20.;
    let external_diameter_mm_min = 22.;
    let insulation_thickness_mm_min = 25.;
    let surface_reflectivity = false;
    let pipe_contents = "water";
    let insulation_thermal_conductivity = 0.035;

    // Maximum primary-pipework length is 5 % of the ground-floor area for both
    // houses and flats. Earlier code used TFA for flats, which overstated the
    // cap by up to a factor of the storey count for multi-storey flats.
    let length_max = 0.05
        * input
            .ground_floor_area()?
            .ok_or_else(|| anyhow!("FHS Notional wrapper expected ground floor area to be set"))?;

    let mut primary_pipework = input.primary_pipework_clone()?;

    match primary_pipework {
        None => {
            primary_pipework = Some(vec![serde_json::from_value::<WaterPipework>(json!({
                "location": "internal",
                "internal_diameter_mm": internal_diameter_mm_min,
                "external_diameter_mm": external_diameter_mm_min,
                "length": length_max,
                "insulation_thermal_conductivity": insulation_thermal_conductivity,
                "insulation_thickness_mm": insulation_thickness_mm_min,
                "surface_reflectivity": surface_reflectivity,
                "pipe_contents": pipe_contents
            }))?]);
        }
        Some(ref mut primary_pipework) => {
            for pipework in primary_pipework.iter_mut() {
                let length = pipework.length;
                let internal_diameter_mm =
                    pipework.internal_diameter_mm.max(internal_diameter_mm_min);
                let external_diameter_mm =
                    pipework.external_diameter_mm.max(external_diameter_mm_min);

                // Update insulation thickness based on internal diameter
                let adjusted_insulation_thickness_mm_min = if internal_diameter_mm > 25. {
                    35.
                } else {
                    insulation_thickness_mm_min
                };

                // Primary pipework should not be greater than maximum length
                let length = length.min(length_max);

                // Update pipework
                *pipework = serde_json::from_value(json!({
                    "location": "internal",
                    "internal_diameter_mm": internal_diameter_mm,
                    "external_diameter_mm": external_diameter_mm,
                    "length": length,
                    "insulation_thermal_conductivity": insulation_thermal_conductivity,
                    "insulation_thickness_mm": adjusted_insulation_thickness_mm_min,
                    "surface_reflectivity": surface_reflectivity,
                    "pipe_contents": pipe_contents
                }))?;
            }
        }
    }

    Ok(primary_pipework.unwrap())
}

fn remove_pv_diverter_if_present(
    input: &mut InputForProcessing,
) -> JsonAccessResult<&mut InputForProcessing> {
    input.remove_all_diverters_from_energy_supplies()
}

fn remove_electric_battery_if_present(
    input: &mut InputForProcessing,
) -> JsonAccessResult<&mut InputForProcessing> {
    input.remove_all_batteries_from_energy_supplies()
}

fn edit_space_heating_system(
    input: &mut InputForProcessing,
    cold_water_source: &str,
    total_floor_area: f64,
    heat_network_type: Option<HeatNetworkType>,
    custom_energy_supply_factors: &mut IndexMap<ArcStr, CustomEnergySourceFactor>,
    is_fee: bool,
    #[cfg(test)] canned_calc_design_capacity: Option<(IndexMap<ArcStr, f64>, f64)>,
) -> anyhow::Result<()> {
    // FEE calculation which doesn't need the space heating system at this stage.
    if !is_fee {
        // If Actual dwelling is heated with heat networks - Notional heated with HIU.
        // Otherwise, notional heated with an air to water heat pump
        let (design_capacity_map, design_capacity_overall) = calc_design_capacity(
            input,
            #[cfg(test)]
            canned_calc_design_capacity,
        )?;

        if let Some(heat_network_type @ (HeatNetworkType::SleevedDhn | HeatNetworkType::Communal)) =
            heat_network_type
        {
            edit_add_heatnetwork_heating(
                input,
                cold_water_source,
                custom_energy_supply_factors,
                heat_network_type == HeatNetworkType::Communal,
            )?;
            let ecodesign_controller: EcoDesignController =
                serde_json::from_value(json!({"ecodesign_control_class": 1}))?;
            replace_space_heating_system(
                input,
                &design_capacity_map,
                55.,
                8.,
                20.,
                NOTIONAL_HIU,
                &ecodesign_controller,
            )?;
        } else {
            edit_add_heatpump_heating(input, design_capacity_overall)?;
            let ecodesign_controller: EcoDesignController = serde_json::from_value(json!({
                "ecodesign_control_class": 2,
                "max_outdoor_temp": 20,
                "min_flow_temp": 21,
                "min_outdoor_temp": 0,
            }))?;
            replace_space_heating_system(
                input,
                &design_capacity_map,
                45.,
                12.,
                5.,
                NOTIONAL_HP,
                &ecodesign_controller,
            )?;
            edit_storagetank(input, cold_water_source, total_floor_area)?;
        }
    };

    Ok(())
}

fn edit_space_cool_system(input: &mut InputForProcessing) -> anyhow::Result<()> {
    let part_o_active_cooling_required = input.part_o_active_cooling_required()?.unwrap_or(false);

    if part_o_active_cooling_required {
        // Update SpaceCoolSystems to have notional values
        input.set_efficiency_for_all_space_cool_systems(5.1)?;
        input.set_frac_convective_for_all_space_cool_systems(0.95)?;
        input.set_energy_supply_for_all_space_cool_systems(ENERGY_SUPPLY_NAME_ELECTRICITY)?;
    } else {
        // Remove all SpaceCoolSystems and all references to them
        input.remove_space_cool_systems()?;
        input.remove_space_cool_systems_for_all_zones()?;
    }

    Ok(())
}

fn calc_design_capacity(
    input: &InputForProcessing,
    #[cfg(test)] canned_result: Option<(IndexMap<ArcStr, f64>, f64)>,
) -> anyhow::Result<(IndexMap<ArcStr, f64>, f64)> {
    #[cfg(test)]
    {
        if let Some(canned_result) = canned_result {
            return Ok(canned_result);
        }
    }

    // Create a deep copy as init_resistance_or_uvalue() will add u_value & r_c
    // which will raise warning when called second time
    let mut input = input.clone();

    // Calculate heat transfer coefficients and heat loss parameters
    set_temp_internal_static_calcs(&mut input)?;

    // Override the "Standard"/"Pulse" choice value with the "Standard" test pressure (50)
    input.set_test_pressure_for_infiltration_ventilation_leaks(50.)?;

    // following scope massages the zone JSON values to get them into a shape where they can be successfully deserialised into a HEM ZoneDictionary
    {
        create_thermal_penetration(&mut input)?;
        for zone_key in input.zone_keys()? {
            input.set_init_temp_setpoint_for_zone(&zone_key, 20.)?; // set a temp of 20ºC just to give it a valid value
        }
    }

    let HtcHlpCalculation {
        htc_map: htc_dict, ..
    } = calc_htc_hlp(&input.as_input_for_calc_htc_hlp()?, None)?;

    // Calculate design capacity
    let min_air_temp = *input.external_conditions()?.air_temperatures().as_ref().ok_or_else(|| anyhow!("FHS Notional wrapper expected to have air temperatures merged onto the input structure."))?.iter().min_by(|a, b| a.total_cmp(b)).ok_or_else(|| anyhow!("FHS Notional wrapper expects air temperature list set on input structure not to be empty."))?;
    let set_point = LIVING_ROOM_SETPOINT_FHS.max(REST_OF_DWELLING_SETPOINT_FHS);
    let temperature_difference = set_point - min_air_temp;
    let design_capacity_map: IndexMap<ArcStr, f64> = input
        .zone_keys()?
        .into_iter()
        .map(|key| {
            (key.clone(), {
                let design_heat_loss = htc_dict[key.as_str()] * temperature_difference;
                let design_capacity = 2. * design_heat_loss;
                design_capacity / WATTS_PER_KILOWATT as f64
            })
        })
        .collect();

    let design_capacity_overall = design_capacity_map
        .values()
        .copied()
        .sum_with_accumulator::<Sum2<_>>();

    Ok((design_capacity_map, design_capacity_overall))
}

/// Initialise temperature setpoints for all zones.
/// The initial set point is needed to call the Project class.
/// Set as 18C for now. The FHS wrapper will overwrite temp_setpnt_init '''
#[cfg(test)]
fn initialise_temperature_setpoints(input: &mut InputForProcessing) -> anyhow::Result<()> {
    for zone_key in input.zone_keys()? {
        input.set_init_temp_setpoint_for_zone(zone_key.as_str(), 18.)?;
    }
    Ok(())
}

/// Divide the notional dwelling's inverter peak power between its PV arrays.
///
/// The notional's total is the actual dwelling's total, or the lower limit where that is larger,
/// so the limit applies once for the dwelling and not once for each array the actual dwelling
/// happens to declare.
///
/// The total is divided in proportion to the panel capacity behind each array, which is what
/// makes the notional's generation independent of how those arrays were divided up. The core
/// takes an inverter's efficiency from its own load ratio, its input over its rated capacity, so
/// giving every array the same panels-to-inverter ratio gives every array the same load ratio,
/// and that is the ratio one inverter carrying all the panels would run at. Dividing by the
/// actual dwelling's own inverter split instead would leave an array with few panels heavily
/// over-inverted and one with many panels under-inverted, both away from the ratio the dwelling
/// as a whole implies, and would keep the notional sensitive to a choice the assessor made.
///
/// Args:
///     peak_power_panels: panel peak power in kW, by array name. Only the proportions are used,
///             so the actual dwelling's figures serve: the notional scales them all by one factor.
///     inverter_peak_power_actual: the actual dwelling's inverter peak power in kW, by array
///             name. Only the total is used.
///     min_peak_power_kW: lower limit on the dwelling's total inverter peak power, in kW.
///
/// Returns:
///     The notional dwelling's inverter peak power in kW, by array name.
fn notional_inverter_peak_power<'a>(
    peak_power_panels: &IndexMap<&'a str, f64>,
    inverter_peak_power_actual: &IndexMap<&str, f64>,
    min_peak_power_kw: f64,
) -> IndexMap<&'a str, f64> {
    let total_notional = max_of_2(
        min_peak_power_kw,
        inverter_peak_power_actual
            .values()
            .copied()
            .sum_with_accumulator::<Sum2<_>>(),
    );
    let total_panels = peak_power_panels
        .values()
        .copied()
        .sum_with_accumulator::<Sum2<_>>();

    // Panel peak power is a required input with a positive minimum, so the total cannot be zero.
    // Dividing before multiplying keeps a single array on exactly the total.
    peak_power_panels
        .iter()
        .map(|(&name, peak_power)| (name, total_notional * (peak_power / total_panels)))
        .collect()
}

fn add_solar_pv(
    input: &mut InputForProcessing,
    is_fee: bool,
    total_floor_area: f64,
) -> anyhow::Result<()> {
    if !is_fee {
        let ground_floor_area = input
            .ground_floor_area()?
            .ok_or_else(|| anyhow!("notional wrapper expected ground floor area to be set"))?;

        let peak_kw = match input.build_type()?.as_str() {
            "house" => ground_floor_area * 0.4 / 4.5,
            "flat" => {
                let storeys_in_building = input
                    .storeys_in_building()?
                    .ok_or_else(|| anyhow!("expected storeys_in_building for build_type flat"))?;
                total_floor_area * 0.4 / (4.5 * storeys_in_building as f64)
            }
            unknown_type => bail!("unexpected building type '{unknown_type}' encountered"),
        };

        // If actual has no solar panels then notional will also have nothing
        if let Some(on_site_generation) = input.on_site_generation()? {
            // Lower limit on the dwelling's total inverter power in kW, matching the 3.68 kW
            // single-phase threshold in ENA EREC G98, which applies per connection rather than
            // per inverter. An individual array of the notional may therefore fall below it.
            let min_inverter_peak_power_kw: f64 = 3.68;
            let capacity = on_site_generation.len();
            let mut peak_power_panels: IndexMap<&str, f64> = IndexMap::with_capacity(capacity);
            let mut inverter_ac_panels: IndexMap<&str, f64> = IndexMap::with_capacity(capacity);
            let mut inverter_dc_panels: IndexMap<&str, f64> = IndexMap::with_capacity(capacity);
            let mut total_peak_power = Sum2::zero();

            for (name, panel) in on_site_generation {
                let peak_power = panel
                    .get("peak_power")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| anyhow!("peak_power not found or not a float"))?;
                peak_power_panels.insert(name, peak_power);

                inverter_ac_panels.insert(
                    name,
                    panel
                        .get("inverter_peak_power_ac")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| {
                            anyhow!("inverter_peak_power_ac not found or not a float")
                        })?,
                );

                inverter_dc_panels.insert(
                    name,
                    panel
                        .get("inverter_peak_power_dc")
                        .and_then(Value::as_f64)
                        .ok_or_else(|| {
                            anyhow!("inverter_peak_power_dc not found or not a float")
                        })?,
                );

                total_peak_power += peak_power;
            }

            // If the calculated peak_kW is less than the actual total power,
            // scale the actual values down to match the peak by applying a scaling factor.
            // The scaling factor is capped at a minimum of 1.0 to avoid scaling up.
            let scaling_factor = 1.0f64.min(peak_kw / total_peak_power.sum());

            let inverter_peak_power_ac = notional_inverter_peak_power(
                &peak_power_panels,
                &inverter_ac_panels,
                min_inverter_peak_power_kw,
            );
            let inverter_peak_power_dc = notional_inverter_peak_power(
                &peak_power_panels,
                &inverter_dc_panels,
                min_inverter_peak_power_kw,
            );

            let mut notional_panels: IndexMap<String, Value> = IndexMap::with_capacity(capacity);

            for (name, panel) in on_site_generation {
                let pv_peak_power = peak_power_panels[name.as_str()] * scaling_factor;
                let pv_area = 4.5 * pv_peak_power;
                // PV width and height based on 2:1 aspect ratio
                let pv_height = (pv_area / 2.).powf(0.5);
                let pv_width = 2. * pv_height;

                let mut updated_panel = panel.clone();
                let updated_panel = updated_panel
                    .as_object_mut()
                    .ok_or_else(|| anyhow!("panel not an object"))?;

                updated_panel.insert("peak_power".into(), json!(pv_peak_power));
                updated_panel.insert(
                    "inverter_peak_power_ac".into(),
                    json!(inverter_peak_power_ac[name.as_str()]),
                );
                updated_panel.insert(
                    "inverter_peak_power_dc".into(),
                    json!(inverter_peak_power_dc[name.as_str()]),
                );
                updated_panel.insert("height".into(), json!(pv_height));
                updated_panel.insert("width".into(), json!(pv_width));

                notional_panels.insert(name.clone(), json!(updated_panel));
            }

            input.set_on_site_generation(json!(notional_panels))?;
        }
    }

    Ok(())
}

fn calculate_cylinder_volume(daily_hwd: Vec<f64>) -> f64 {
    // Data from the table
    let percentiles_kwh = [3.7, 4.4, 5.2, 5.9, 6.7, 7.4, 8.1, 8.9, 9.6, 10.3, 11.1];
    let vessel_sizes_litres = [
        165., 190., 215., 240., 265., 290., 315., 340., 365., 390., 415.,
    ];

    // Calculate the 75th percentile of daily hot water demand
    let percentile_75_kwh = percentile(daily_hwd, 75);

    // Use linear interpolation to find the appropriate vessel size
    let interpolated_size_litres =
        np_interp(percentile_75_kwh, &percentiles_kwh, &vessel_sizes_litres);
    let mut interpolated_size_litres = interpolated_size_litres.round();

    // If the size of the hot water storage vessel is unavailable, the next
    // largest size available should be selected
    if !vessel_sizes_litres.contains(&interpolated_size_litres) {
        for size in vessel_sizes_litres {
            if size > interpolated_size_litres {
                interpolated_size_litres = size;
                break;
            }
        }
    }

    interpolated_size_litres
}

fn round_by_precision(src: f64, precision: f64) -> f64 {
    (precision * src).round() / precision
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::future_homes_standard::future_homes_standard::create_zone_area;
    use approx::assert_relative_eq;
    use home_energy_model::input::{
        EnergySupplyDetails, HeatSourceWet, HeatSourceWetDetails,
        HotWaterSource as HotWaterSourceInput, HotWaterSourceDetails, SpaceHeatSystemDetails,
    };
    use home_energy_model::input::{PhotovoltaicSystem, WasteWaterHeatRecovery};
    use indexmap::indexmap;
    use rstest::{fixture, rstest};
    use serde_json::json;
    use std::borrow::BorrowMut;
    use std::io::{BufReader, Cursor};

    #[fixture]
    fn test_input() -> InputForProcessing {
        let reader = BufReader::new(Cursor::new(include_str!(
            "./test_assets/fixtures/test_future_homes_standard_notional_input_data.json"
        )));
        let mut input = InputForProcessing::init_with_json_skip_validation(reader).expect(
            "expected valid test_future_homes_standard_notional_input_data.json to be present",
        );

        create_zone_area(&mut input).unwrap();

        // following corrections are because test input data from upstream doesn't match schema
        // remove number field from shading segments
        input.input["ExternalConditions"]["shading_segments"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .for_each(|segment| {
                segment.as_object_mut().unwrap().remove("number");
            });

        // add is_export_capable: false for all energy supplies
        input.input["EnergySupply"]
            .as_object_mut()
            .unwrap()
            .values_mut()
            .for_each(|supply| {
                supply["is_export_capable"] = json!(false);
            });

        // add valid Leaks node to InfiltrationVentilation
        input.input["InfiltrationVentilation"]["Leaks"] = json!({
            "ventilation_zone_height": 6,
            "test_pressure": 50,
            "test_result": 1.2,
            "env_area": 220
        });

        // add valid Vents node to InfiltrationVentilation
        input.input["InfiltrationVentilation"]["Vents"] = json!({});

        // add other missing InfiltrationVentilation nodes
        input.input["InfiltrationVentilation"]["altitude"] = json!(30);
        input.input["InfiltrationVentilation"]["cross_vent_possible"] = json!(true);
        input.input["InfiltrationVentilation"]["shield_class"] = json!("Normal");
        input.input["InfiltrationVentilation"]["terrain_class"] = json!("OpenField");

        input
    }

    #[fixture]
    fn tfa(test_input: InputForProcessing) -> f64 {
        calc_tfa(&test_input).unwrap()
    }

    #[fixture]
    fn is_fee() -> bool {
        false
    }

    #[rstest]
    fn test_edit_lighting_efficacy(mut test_input: InputForProcessing) {
        // Given bulb efficacies not set to 120
        for zone in test_input.input["Zone"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            for bulb in zone["Lighting"]["bulbs"].as_array_mut().unwrap().iter_mut() {
                bulb["efficacy"] = json!(56);
            }
        }

        // When the notional's edit_lighting_efficacy() is called
        edit_lighting_efficacy(&mut test_input).unwrap();

        // Then the efficacy of all bulbs is set to 120
        for zone in test_input.input["Zone"].as_object().unwrap().values() {
            for bulb in zone["Lighting"]["bulbs"].as_array().unwrap().iter() {
                assert_eq!(bulb["efficacy"].as_f64().unwrap(), 120.);
            }
        }
    }

    #[rstest]
    fn test_edit_opaque_ajdztu_elements(mut test_input: InputForProcessing) {
        // Given an example input to the notional FHS
        // When the thermal properties of opaque or adjacent unconditioned elements are set
        edit_opaque_adjztu_elements(&mut test_input).unwrap();

        // Then party walls are not adjusted, using whichever input method is used intact
        let mut whole_dwelling_u_values: IndexMap<String, (Option<f64>, Option<f64>)> =
            indexmap! {};

        for (key, value) in test_input.input["Zone"]["whole dwelling"]["BuildingElement"]
            .as_object()
            .unwrap()
        {
            if ["BuildingElementPartyWall", "BuildingElementOpaque"]
                .contains(&value["type"].as_str().unwrap())
            {
                whole_dwelling_u_values.insert(
                    key.into(),
                    (
                        value
                            .get("thermal_resistance_construction")
                            .and_then(|v| v.as_f64()),
                        value.get("u_value").and_then(|v| v.as_f64()),
                    ),
                );
            }
        }

        let expected: IndexMap<String, (Option<f64>, Option<f64>)> = indexmap! {
            "wall 0".into() => (Some(0.7), None),  // a party wall - thermal resistance left as is
            "wall 1".into() => (None, Some(1.0)),  // non party - door = notional 1
            "wall 2".into() => (None, Some(0.18)),  // non party - horizontal = notional 0.18
            "wall 3".into() => (Some(3.3), None),  // a party wall - thermal resistance left as is
            "wall 4".into() => (None, Some(0.11)),  // non party - upwards (ceiling) = notional 0.11
        };

        assert_eq!(whole_dwelling_u_values, expected);
    }

    #[test]
    fn test_edit_opaque_ajdztu_elements_sets_walls_to_an_unheated_space() {
        // Given walls, a ceiling and a floor between the dwelling and an unheated space, each
        // carrying the actual dwelling's construction and the resistance of the space beyond
        let input_json = json!({
            "Zone": {
                "z": {
                    "BuildingElement": ([("wall", 90), ("ceiling", 0), ("floor", 180)]
                        .into_iter()
                        .map(|(name, pitch)| (name, json!({
                            "type": "BuildingElementAdjacentUnconditionedSpace_Simple",
                            "pitch": pitch,
                            "thermal_resistance_construction": 2.5,
                            "thermal_resistance_unconditioned_space": 0.5,
                        })))
                        .collect::<Value>())
                }
            }
        });
        let mut input = InputForProcessing { input: input_json };

        // When the notional fabric is applied
        edit_opaque_adjztu_elements(&mut input).unwrap();

        // Then each takes the notional U-value for its heat flow direction, and the declared
        // construction resistance is removed so the engine cannot prefer it over that U-value
        let elements = &input.input["Zone"]["z"]["BuildingElement"];

        assert_eq!(elements["wall"]["u_value"], 0.18);
        assert_eq!(elements["ceiling"]["u_value"], 0.11);
        assert_eq!(elements["floor"]["u_value"], 0.13);

        for element in elements.as_object().unwrap().values() {
            assert!(element.get("thermal_resistance_construction").is_none());
            // And the resistance of the unheated space is left as the assessor declared it. It
            // describes the space beyond the element rather than the dwelling's fabric, so it is
            // inherited like the dwelling's other as-built context, the notional being the same
            // dwelling with notional fabric rather than a different arrangement of spaces.
            assert_eq!(element["thermal_resistance_unconditioned_space"], 0.5);
        }
    }

    #[rstest]
    fn test_edit_party_walls_removes_party_wall_lining_type(mut test_input: InputForProcessing) {
        // Given an actual building with an unfilled_sealed party wall
        test_input.input["Zone"]["whole dwelling"]["BuildingElement"]["wall 3"] = json!({
            "type": "BuildingElementPartyWall",
            "thermal_resistance_construction": 3.3,
            "areal_heat_capacity": "Very light",
            "mass_distribution_class": "I: Mass concentrated at internal side",
            "pitch": 90,
            "area": 15.0,
            "party_wall_cavity_type": "unfilled_sealed",
            "party_wall_lining_type": "dry_lined",
        });

        // When notional building is created
        edit_party_walls(&mut test_input).unwrap();

        // Then the party wall's party_wall_cavity_type is changed to filled_sealed
        assert_eq!(
            test_input.input["Zone"]["whole dwelling"]["BuildingElement"]["wall 3"]
                ["party_wall_cavity_type"],
            "filled_sealed"
        );
        // And any properties contingent on party_wall_cavity_type are removed
        assert!(
            test_input.input["Zone"]["whole dwelling"]["BuildingElement"]["wall 3"]
                .get("party_wall_lining_type")
                .is_none()
        );
    }

    #[rstest]
    fn test_edit_party_walls_zeroes_whole_wall_uvalue(mut test_input: InputForProcessing) {
        // Given an actual building whose party wall loses heat and so declares a
        // non-zero whole-wall U-value for the compliance report
        test_input.input["Zone"]["whole dwelling"]["BuildingElement"]["wall 3"] = json!({
            "type": "BuildingElementPartyWall",
            "thermal_resistance_construction": 3.3,
            "areal_heat_capacity": "Very light",
            "mass_distribution_class": "I: Mass concentrated at internal side",
            "pitch": 90,
            "area": 15.0,
            "party_wall_cavity_type": "unfilled_sealed",
            "party_wall_lining_type": "dry_lined",
            "u_value_whole_wall": 0.2,
        });

        // When notional building is created
        edit_party_walls(&mut test_input).unwrap();

        // Then the whole-wall U-value is zeroed to match the filled_sealed cavity type
        // the notional forces, which loses no heat
        assert_eq!(
            test_input.input["Zone"]["whole dwelling"]["BuildingElement"]["wall 3"]
                ["u_value_whole_wall"],
            0
        );
    }

    #[rstest]
    fn test_edit_ground_floors(mut test_input: InputForProcessing) {
        let test_input = test_input.borrow_mut();

        edit_ground_floors(test_input).unwrap();

        for zone in test_input.input["Zone"].as_object().unwrap().values() {
            for building_element in zone["BuildingElement"].as_object().unwrap().values() {
                if building_element["type"] == "BuildingElementGround" {
                    assert_eq!(building_element["u_value"], 0.13);
                    assert_eq!(
                        building_element["thermal_resistance_floor_construction"],
                        6.12
                    );
                    assert_eq!(building_element["psi_wall_floor_junc"], 0.16);
                }
            }
        }
    }

    #[rstest]
    fn test_edit_ground_floors_removes_smart_air_bricks(mut test_input: InputForProcessing) {
        // Given a suspended floor with smart air bricks, the control the wrapper attaches to
        // them, and the airtightness-test vent state
        test_input.input["Zone"]["zone 1"]["BuildingElement"]["ground"] = json!({
            "type": "BuildingElementGround",
            "floor_type": "Suspended_floor",
            "area_per_perimeter_vent": 0.003,
            "smart_air_bricks": true,
            "Control_smart_air_brick": "SmartAirBrick_Control",
            "vents_open_during_airtightness_test": true,
        });

        // When the notional ground floor specification is applied
        edit_ground_floors(&mut test_input).unwrap();

        // Then all three are removed: the notional has fixed air bricks whatever the actual
        // dwelling has, and the core forbids the airtightness-test state without a control.
        // This edits the actual dwelling's elements in place, so they must be removed rather
        // than merely not set.
        let element = &test_input.input["Zone"]["zone 1"]["BuildingElement"]["ground"];

        assert!(element.get("smart_air_bricks").is_none());
        assert!(element.get("Control_smart_air_brick").is_none());
        assert!(element.get("vents_open_during_airtightness_test").is_none());
        // And the vent opening area is untouched, being ordinary suspended-floor geometry
        assert_eq!(element["area_per_perimeter_vent"], 0.003);
    }

    #[test]
    fn test_edit_ground_floors_drops_declared_basement_wall_uvalue() {
        // Given a heated basement carrying the U-value the actual dwelling declared for the
        // compliance report. Only a heated basement can carry one: an unheated basement wall
        // sits outside the heated envelope, so the input is not offered there and the schema
        // rejects it, which is why no unheated case appears here.
        let input_json = json!({
            "Zone": {
                "z": {
                    "BuildingElement": {
                        "heated_basement": {
                            "type": "BuildingElementGround",
                            "floor_type": "Heated_basement",
                            "thermal_resist_walls_base": 0.5,
                            "u_value_basement_wall": 0.203,
                        }
                    }
                }
            }
        });
        let mut input = InputForProcessing { input: input_json };

        // When the notional ground specification is applied
        edit_ground_floors(&mut input).unwrap();

        // Then the declared value is gone: the wall it described has just been given the
        // notional construction, so the actual dwelling's figure describes a different wall,
        // and no notional one is derived to replace it
        let elements = &input.input["Zone"]["z"]["BuildingElement"];

        assert!(elements["heated_basement"]
            .get("u_value_basement_wall")
            .is_none());
    }

    #[rstest]
    fn test_edit_ground_floors_sets_notional_basement_walls(mut test_input: InputForProcessing) {
        // Given ground elements carrying the actual dwelling's basement wall fabric:
        // a heated basement, an unheated basement, and a non-basement slab
        test_input.input["Zone"]["z"]["BuildingElement"] = json!({
            "heated_basement": {
                "type": "BuildingElementGround",
                "floor_type": "Heated_basement",
                "thermal_resist_walls_base": 0.5,
            },
            "unheated_basement": {
                "type": "BuildingElementGround",
                "floor_type": "Unheated_basement",
                "thermal_resist_walls_base": 0.5,
                "thermal_transm_walls": 1.5,
            },
            "slab": {
                "type": "BuildingElementGround",
                "floor_type": "Slab_no_edge_insulation",
            },
        });

        // When the notional ground specification is applied
        edit_ground_floors(&mut test_input).unwrap();

        let elements = &test_input.input["Zone"]["z"]["BuildingElement"];

        // Then every ground element takes the notional floor specification
        for element in elements.as_object().unwrap().values() {
            assert_eq!(element["u_value"], 0.13);
            assert_eq!(element["thermal_resistance_floor_construction"], 6.12);
            assert_eq!(element["psi_wall_floor_junc"], 0.16);
        }

        // And both basement types take the notional wall construction resistance: the
        // fabric equivalent of a 0.18 W/m2.K external wall. Rather than pin the exact
        // figure (which would track hem-core's internal surface-resistance coefficients
        // in lockstep and so never detect a change to them), assert the physical round
        // trip: the returned construction resistance, combined with the BS EN ISO 6946
        // vertical-wall surface resistances (R_si = 0.13, R_se = 0.04 m2.K/W),
        // reconstructs the 0.18 W/m2.K target. The tolerance absorbs the small
        // difference between those nominal surface resistances and the engine's.
        let (r_si, r_se) = (0.13, 0.04);

        for basement in ["heated_basement", "unheated_basement"] {
            let r_construction = &elements[basement]["thermal_resist_walls_base"]
                .as_f64()
                .unwrap();
            let reconstructed_u = 1.0 / (r_si + r_construction + r_se);

            assert_relative_eq!(reconstructed_u, 0.18, max_relative = 1e-3);
        }

        // And the unheated basement's above-ground wall portion takes the notional wall U-value
        assert_eq!(
            elements["unheated_basement"]["thermal_transm_walls"]
                .as_f64()
                .unwrap(),
            0.18
        );

        // And basement wall properties are not added to the non-basement slab, nor is the
        // above-ground wall transmittance added to the heated basement
        assert!(elements["slab"].get("thermal_resist_walls_base").is_none());
        assert!(elements["slab"].get("thermal_transm_walls").is_none());
        assert!(elements["heated_basement"]
            .get("thermal_transm_walls")
            .is_none());
    }

    #[rstest]
    fn test_edit_thermal_bridging(mut test_input: InputForProcessing) {
        let test_input = test_input.borrow_mut();

        edit_thermal_bridging(test_input).unwrap();

        for thermal_bridging in test_input
            .all_thermal_bridgings()
            .unwrap()
            .into_iter()
            .filter_map(|t| t.as_object())
            .flat_map(|v| v.values())
            .filter_map(|v| v.as_object())
        {
            let bridging_type = thermal_bridging.get("type").unwrap().as_str().unwrap();
            if bridging_type == "ThermalBridgePoint" {
                assert_eq!(
                    thermal_bridging
                        .get("heat_transfer_coeff")
                        .unwrap()
                        .as_f64()
                        .unwrap(),
                    0.0
                );
            } else if bridging_type == "ThermalBridgeLinear" {
                let junction_type = thermal_bridging
                    .get("junction_type")
                    .unwrap()
                    .as_str()
                    .unwrap();
                assert!(TABLE_R2.contains_key(junction_type));
                assert_eq!(
                    thermal_bridging
                        .get("linear_thermal_transmittance")
                        .unwrap()
                        .as_f64()
                        .unwrap(),
                    TABLE_R2[junction_type]
                );
            } else {
                panic!("Unknown thermal bridging type '{bridging_type}' encountered");
            }
        }
    }

    #[test]
    fn test_a_window_matches_a_wall_measured_to_a_different_fraction() {
        // Given a wall and the window it holds, each angle measured separately so that the two
        // descriptions of one plane differ in their last figure
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 137.4, "pitch": 90.0, "area": 10.0})};
        let window = json!({"orientation360": 137.5, "pitch": 90.2});

        // When the walls holding the window are sought
        let matched = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &window,
            "window 0".into(),
        )
        .unwrap();

        // Then the wall is found, an assessment not turning on the last figure of a measurement
        assert_eq!(json!(matched["wall 0"]), walls_roofs["wall 0"]);
    }

    #[test]
    fn test_a_window_does_not_match_a_wall_on_another_facade() {
        // Given a wall facing a different way by more than the tolerance
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 140.0, "pitch": 90.0, "area": 10.0})};
        let window = json!({"orientation360": 137.5, "pitch": 90.0});

        // When the walls holding the window are sought, then it is reported rather than being
        // given to whichever wall happens to be nearest, which would move the area silently
        let result = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &window,
            "window 0".into(),
        );

        // And the message names the window and the angles it faces
        let error_message = result.unwrap_err().to_string();

        assert!(error_message.contains("'window 0'"));
        assert!(error_message.contains("orientation 137.5"));
        assert!(error_message.contains("pitch 90"));
    }

    #[test]
    fn test_a_rooflight_does_not_match_a_wall_across_the_roof_boundary() {
        // Given a rooflight just inside the roof side of the boundary the core draws at 60
        // degrees, and a wall just outside it, less than the tolerance apart in pitch
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 180.0, "pitch": 60.4, "area": 10.0})};
        let rooflight = json!({"orientation360": 180.0, "pitch": 59.6});

        // When the elements holding the rooflight are sought, then the wall is not offered:
        // the notional dwelling gives a roof and a wall U-values of their own, so matching
        // across the boundary would hand the area the glazing limit removes to the wrong one
        let result = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &rooflight,
            "rooflight 0".into(),
        );

        // And the message says which boundary was not crossed
        let error_message = result.unwrap_err().to_string();

        assert!(error_message.contains("'rooflight 0'"));
        assert!(error_message.contains("60 degree boundary between roofs and walls"));
    }

    #[test]
    fn test_a_rooflight_matches_a_roof_measured_to_a_different_fraction() {
        // Given a roof and the rooflight it holds, both on the roof side of the boundary and
        // measured separately so that the two descriptions of one plane differ
        let walls_roofs = indexmap! {"roof 0".into() => json!({"orientation360": 180.0, "pitch": 59.2, "area": 10.0})};
        let rooflight = json!({"orientation360": 180.0, "pitch": 59.6});

        // When the elements holding the rooflight are sought
        let matched = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &rooflight,
            "rooflight 0".into(),
        )
        .unwrap();

        // Then the roof is found: the tolerance still applies within a heat flow direction
        assert_eq!(json!(matched["roof 0"]), walls_roofs["roof 0"]);
    }

    #[test]
    fn test_a_window_matches_a_wall_across_north() {
        // Given a wall and window either side of north, a tenth of a degree apart in the
        // direction they face but nearly a full turn apart as declared
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 359.95, "pitch": 90.0, "area": 10.0})};
        let window = json!({"orientation360": 0.05, "pitch": 90.0});

        // When the walls holding the window are sought
        let matched = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &window,
            "window 0".into(),
        )
        .unwrap();

        // Then the wall is found: the shorter way round says how far apart they face
        assert_eq!(json!(matched["wall 0"]), walls_roofs["wall 0"]);
    }

    #[test]
    fn test_a_window_matches_a_wall_a_tenth_inside_the_tolerance() {
        // Given a wall nine tenths of a degree from the window in each angle, the far side of
        // the tolerance from the measurements a fraction apart that it is there to admit
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 180.0, "pitch": 90.0, "area": 10.0})};
        let window = json!({"orientation360": 180.9, "pitch": 90.9});

        // When the walls holding the window are sought
        let matched = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &window,
            "window 0".into(),
        )
        .unwrap();

        // Then the wall is found, the tolerance holding to the degree it states
        assert_eq!(json!(matched["wall 0"]), walls_roofs["wall 0"]);
    }

    #[test]
    fn test_a_window_does_not_match_a_wall_a_tenth_outside_the_tolerance() {
        // Given a wall facing a tenth of a degree further round than the tolerance admits
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 180.0, "pitch": 90.0, "area": 10.0})};
        let window = json!({"orientation360": 181.1, "pitch": 90.0});

        // When the walls holding the window are sought, then it is reported: a degree is the
        // width of a measurement, and a facade is a right angle from its neighbour
        let result = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &window,
            "window 0".into(),
        );

        assert!(result.is_err());
    }

    #[test]
    fn test_a_window_does_not_match_a_wall_tilted_outside_the_tolerance() {
        // Given a wall tilted a tenth of a degree further from the window than the tolerance
        // admits, both of them walls by the boundary the core draws at 60 degrees
        let walls_roofs = indexmap! {"wall 0".into() => json!({"orientation360": 180.0, "pitch": 90.0, "area": 10.0})};
        let window = json!({"orientation360": 180.0, "pitch": 91.1});

        // When the walls holding the window are sought, then it is reported: the tolerance on
        // pitch is the same degree as the tolerance on orientation
        let result = find_walls_roofs_with_same_orientation_and_pitch(
            &walls_roofs,
            &window,
            "window 0".into(),
        );

        assert!(result.is_err());
    }

    #[rstest]
    fn test_calculate_area_diff_and_adjust_glazing_area_scales_openable_geometry(
        mut test_input: InputForProcessing,
    ) {
        // Given a window over-glazed enough to be halved (linear reduction factor 0.5)
        // with a single openable section, in a zone whose base is at ground level
        let window = json!({
            "base_height": 1.0,
            "height": 2.0,
            "width": 3.0,
            "window_part_list": [
                {"free_area_height": 1.6, "mid_height": 2.0, "max_window_open_area": 1.2}
            ],
        });
        test_input.input["Zone"]["z"]["BuildingElement"]["window"] = window.clone();

        // When the glazing area is reduced
        let area_diff = calculate_area_diff_and_adjust_glazing_area(
            &mut test_input,
            0.5,
            &window,
            "window",
            0.,
        )
        .unwrap();

        // Then the glazed dimensions and the freed area are reduced
        let window = &test_input.input["Zone"]["z"]["BuildingElement"]["window"];

        assert_eq!(window["height"], 1.);
        assert_eq!(window["width"], 1.5);
        assert_eq!(area_diff, 4.5); // 2.0 * 3.0 - 1.0 * 1.5

        // And the openable geometry scales with the resized window: area by the
        // square of the factor, free area height by the factor, and the mid-height
        // repositioned about the unchanged sill
        let part = &window["window_part_list"][0];

        assert_eq!(part["max_window_open_area"], 0.3); // 1.2 * 0.5**2
        assert_eq!(part["free_area_height"], 0.8); // 1.6 * 0.5
        assert_eq!(part["mid_height"], 1.5); // sill 1.0 + (2.0 - 1.0) * 0.5
    }

    #[rstest]
    fn test_calculate_area_diff_and_adjust_glazing_area_repositions_about_zone_relative_sill(
        mut test_input: InputForProcessing,
    ) {
        // Given a window in a zone whose base is above ground (base height 1.5):
        // the part mid_height is zone-relative, base_height is ground-relative, so
        // the sill in the zone-relative frame is base_height - ventilation_zone_base
        // = 2.0 - 1.5 = 0.5
        let window = json!({
            "base_height": 2.0,
            "height": 2.0,
            "width": 3.0,
            "window_part_list": [
                {"free_area_height": 1.6, "mid_height": 1.5, "max_window_open_area": 1.2}
            ],
        });
        test_input.input["Zone"]["z"]["BuildingElement"]["window"] = window.clone();

        // When the glazing area is halved
        calculate_area_diff_and_adjust_glazing_area(&mut test_input, 0.5, &window, "window", 1.5)
            .unwrap();

        // Then the mid-height is repositioned about the zone-relative sill, not the
        // ground-relative base height
        let part =
            &test_input.input["Zone"]["z"]["BuildingElement"]["window"]["window_part_list"][0];

        assert_eq!(part["mid_height"], 1.); // sill 0.5 + (1.5 - 0.5) * 0.5
    }

    #[rstest]
    fn test_calculate_area_diff_and_adjust_glazing_area_handles_no_window_parts(
        mut test_input: InputForProcessing,
    ) {
        // Given a fixed (non-openable) window with no openable sections
        // NOTE: the python has another test window that omits the window_part_list field but the
        // field is required by the fhs schema so expected to be present in the rust
        let window = json!({
            "base_height": 2.0,
            "height": 2.0,
            "width": 3.0,
            "window_part_list": [],
        });
        test_input.input["Zone"]["z"]["BuildingElement"]["window"] = window.clone();

        // When the glazing area is reduced
        let area_diff = calculate_area_diff_and_adjust_glazing_area(
            &mut test_input,
            0.5,
            &window,
            "window",
            0.,
        )
        .unwrap();

        // Then the glazed dimensions and freed area are still reduced, without raising
        let window = &test_input.input["Zone"]["z"]["BuildingElement"]["window"];

        assert_eq!(window["height"], 1.0);
        assert_eq!(window["width"], 1.5);
        assert_eq!(area_diff, 4.5); // 2.0 * 3.0 - 1.0 * 1.5
    }

    fn zone_input_for_max_glazing_area_test(u_value: f64, pitch_override: Option<f64>) -> Value {
        json!({"test_zone": {
            "BuildingElement": {
                "test_rooflight": {
                    "type": "BuildingElementTransparent",
                    "pitch": pitch_override.unwrap_or(0.0),
                    "height": 2.0,
                    "width": 1.0,
                    "u_value": u_value,
                    "orientation360": 0.0,
                    "g_value": 0.0,
                    "frame_area_fraction": 0.0,
                    "free_area_height": 0.0,
                    "base_height": 0.0,
                    "max_window_open_area": 3,
                    "mid_height": 1.5,
                    "shading": [],
                    "window_part_list": []
                }
            },
            "ThermalBridging": 1.0,
            "area": 10.0,
            "volume": 20.0
        }})
    }

    #[rstest]
    fn test_calc_max_glazing_area_fraction(mut test_input: InputForProcessing) {
        test_input
            .set_zone(json!({
                "test_zone": {
                    "BuildingElement": {
                        "test_rooflight": {
                            "type": "BuildingElementTransparent",
                            "pitch": 0.0,
                            "height": 2.0,
                            "width": 1.0,
                            "u_value": 1.5, // set field for first assertion
                            // following are necessary fields not mentioned in python fixture
                            "orientation360": 0,
                            "g_value": 1,
                            "frame_area_fraction": 0.5,
                            "base_height": 0,
                            "free_area_height": 2,
                            "mid_height": 1,
                            "max_window_open_area": 0,
                            "window_part_list": [],
                            "shading": [],
                        }
                    }
                }
            }))
            .unwrap();
        assert_eq!(
            calc_max_glazing_area_fraction(&test_input, 80.0).unwrap(),
            0.24375,
            "incorrect max glazing area fraction"
        );
        test_input
            .set_zone(zone_input_for_max_glazing_area_test(1.0, None))
            .unwrap();
        assert_eq!(
            calc_max_glazing_area_fraction(&test_input, 80.0).unwrap(),
            0.25,
            "incorrect max glazing area fraction"
        );
        test_input
            .set_zone(zone_input_for_max_glazing_area_test(1.5, Some(90.)))
            .unwrap();
        assert_eq!(
            calc_max_glazing_area_fraction(&test_input, 80.0).unwrap(),
            0.25,
            "incorrect max glazing area fraction when there are no rooflights"
        );
    }

    #[rstest]
    fn test_calc_max_glazing_area_fraction_when_u_value_is_specified(
        mut test_input: InputForProcessing,
    ) {
        // Given a rooflight with a specified u_value instead of a thermal_resistance_construction
        test_input.input["Zone"] = json!({
            "test_zone": {
                "BuildingElement": {
                    "test_rooflight": {
                        "type": "BuildingElementTransparent",
                        "pitch": 0.0,
                        "height": 2.0,
                        "width": 1.0,
                        "u_value": 1.5,
                    }
                }
            }
        });
        let total_floor_area = 100.;

        // When the max glazing area fraction is calculated
        let max_glazing_area_fraction =
            calc_max_glazing_area_fraction(&test_input, total_floor_area).unwrap();

        // Then its value is based on test_rooflight u-value
        assert_relative_eq!(max_glazing_area_fraction, 0.245);
    }

    #[rstest]
    fn test_calc_max_glazing_area_fraction_when_thermal_resistance_is_specified(
        mut test_input: InputForProcessing,
    ) {
        // Given a rooflight with a specified thermal_resistance_construction instead of a u_value
        test_input.input["Zone"] = json!({
            "test_zone": {
                "BuildingElement": {
                    "test_rooflight": {
                        "type": "BuildingElementTransparent",
                        "pitch": 0.0,
                        "height": 2.0,
                        "width": 1.0,
                        "thermal_resistance_construction": 0.5,
                    }
                }
            }
        });
        let total_floor_area = 100.;

        // When the max glazing area fraction is calculated
        let max_glazing_area_fraction =
            calc_max_glazing_area_fraction(&test_input, total_floor_area).unwrap();

        // Then its value is based on test_rooflight thermal_resistance_construction
        assert_relative_eq!(max_glazing_area_fraction, 0.2439640980006486);
    }

    // this test does not exist in Python HEM
    #[rstest]
    fn test_edit_add_heatnetwork_heating(mut test_input: InputForProcessing) {
        let heat_network_name = "_notional_heat_network";

        let _expected_heat_source_wet: HeatSourceWet = serde_json::from_value(json!({
            NOTIONAL_HIU: {
                "type": "HIU",
                "EnergySupply": heat_network_name,
                "power_max": 45,
                "HIU_daily_loss": 0.8,
                "building_level_distribution_losses": 62,
            }
        }))
        .unwrap();

        let expected_hot_water_source: HotWaterSourceInput = serde_json::from_value(json!({
        "hw cylinder": {
            "type": "HIU",
            "ColdWaterSource": "mains water",
            "HeatSourceWet": NOTIONAL_HIU,
            }
        }))
        .unwrap();

        let heat_network_name = "_notional_heat_network";
        let expected_heat_network_fuel_data: EnergySupplyDetails = serde_json::from_value(json!({
            "fuel": "custom",
            "is_export_capable": false,
        }))
        .unwrap();

        edit_add_heatnetwork_heating(
            &mut test_input,
            "mains water",
            &mut Default::default(),
            true,
        )
        .unwrap();

        assert_eq!(
            json!(test_input.hot_water_source().unwrap()),
            json!(expected_hot_water_source)
        );

        assert_eq!(
            json!(test_input.energy_supply_by_key(heat_network_name).unwrap()),
            json!(expected_heat_network_fuel_data)
        );
    }

    #[test]
    fn test_convert_upwards_element_resistance_to_u_value() {
        // Given a thermal_resistance_construction of an upwards facing building element of 0.8
        let thermal_resistance_construction = 0.8;

        // When the u-value is calculated
        let u_value =
            convert_upwards_element_resistance_to_u_value(thermal_resistance_construction);

        // Then the value is based on the heat transfer coefficients taken from hem core
        // 1 / (thermal_resistance_construction + R_SI_UPWARDS + R_SE)
        // = 1 / (thermal_resistance_construction + 1 / (H_RI + H_CI_UPWARDS) + 1 / (H_CE + H_RE))
        // = 1 / (0.8 + 1 / (5.13 + 5.0) + 1 / (20.0 + 4.14))
        // = 1.0636694403876181
        let expected_value = 1.0636694403876181;
        assert_relative_eq!(u_value, expected_value);
    }

    #[rstest]
    fn test_edit_bath_shower_other_with_no_shower(mut test_input: InputForProcessing) {
        // Given a building with no shower
        test_input.input["HotWaterDemand"]
            .as_object_mut()
            .unwrap()
            .remove("Shower");

        // When the corresponding notional building is created
        edit_bath_shower_other(&mut test_input).unwrap();

        // Then no notional shower is created
        assert!(test_input.input["HotWaterDemand"].get("Shower").is_none());
    }

    #[rstest]
    fn test_edit_bath_shower_other_with_no_bath(mut test_input: InputForProcessing) {
        // Given a building with no bath
        test_input.input["HotWaterDemand"]
            .as_object_mut()
            .unwrap()
            .remove("Bath");

        // When the corresponding notional building is created
        edit_bath_shower_other(&mut test_input).unwrap();

        // Then no notional bath is created
        assert!(test_input.input["HotWaterDemand"].get("Bath").is_none());
    }

    #[rstest]
    fn test_edit_bath_shower_other_converts_instant_elec_shower(
        mut test_input: InputForProcessing,
    ) {
        // Given an actual building with multiple Instant Electric Showers
        test_input.input["HotWaterDemand"]["Shower"] = json!({
            "main": {
                "type": "InstantElecShower",
                "rated_power": 9.0,
                "ColdWaterSource": "mains water",
                "EnergySupply": "mains elec",
            },
            "ensuite": {
                "type": "InstantElecShower",
                "rated_power": 12.0,
                "ColdWaterSource": "mains water",
                "EnergySupply": "mains elec",
            }
        });

        // When the corresponding notional building is created
        edit_bath_shower_other(&mut test_input).unwrap();

        // Then the showers are converted to a MixerShower with the standard
        // flowrate of 8.0 l/min
        let notional_shower_flowrate = 8.;
        let expected_shower = json!({
            "main": {
                "type": "MixerShower",
                "flowrate": notional_shower_flowrate,
                "ColdWaterSource": "mains water",
            },
            "ensuite": {
                "type": "MixerShower",
                "flowrate": notional_shower_flowrate,
                "ColdWaterSource": "mains water",
            },
        });

        assert_eq!(
            test_input.input["HotWaterDemand"]["Shower"],
            expected_shower
        );
    }

    #[rstest]
    fn test_edit_bath_shower_other_standardises_shower_flowrate(
        mut test_input: InputForProcessing,
    ) {
        // Given an actual building with multiple MixerShowers with non-standard flowrates
        test_input.input["HotWaterDemand"]["Shower"] = json!({"main": {"type": "MixerShower", "flowrate": 14.0, "ColdWaterSource": "mains water"},
            "ensuite": {"type": "MixerShower", "flowrate": 13.0, "ColdWaterSource": "mains water"},
        });

        // When the corresponding notional building is created
        edit_bath_shower_other(&mut test_input).unwrap();

        // Then the showers are updated to have a flowrate of 8.0 l/min
        let notional_shower_flowrate = 8.;
        let expected_shower = json!({
            "main": {
                "type": "MixerShower",
                "flowrate": notional_shower_flowrate,
                "ColdWaterSource": "mains water",
            },
            "ensuite": {
                "type": "MixerShower",
                "flowrate": notional_shower_flowrate,
                "ColdWaterSource": "mains water",
            },
        });

        assert_eq!(
            test_input.input["HotWaterDemand"]["Shower"],
            expected_shower
        );
    }

    #[rstest]
    fn test_edit_bath_shower_other_standardises_other_flowrate(mut test_input: InputForProcessing) {
        // Given an actual building with other hot water demand with non-standard flowrates
        test_input.input["HotWaterDemand"]["Other"] = json!({"kitchen": {"ColdWaterSource": "mains water", "flowrate": 15.0},
            "utility": {"ColdWaterSource": "mains water", "flowrate": 8.0},});

        // When the corresponding notional building is created
        edit_bath_shower_other(&mut test_input).unwrap();

        // Then the flowrate of each object is set to a standard value of 6.0 l/min
        let notional_other_flowrate = 6.;
        let expected_other = json!({
            "kitchen": {"ColdWaterSource": "mains water", "flowrate": notional_other_flowrate},
            "utility": {"ColdWaterSource": "mains water", "flowrate": notional_other_flowrate},
        });

        assert_eq!(test_input.input["HotWaterDemand"]["Other"], expected_other);
    }

    #[rstest]
    fn test_edit_bath_shower_other_standardises_bath_size_and_flowrate(
        mut test_input: InputForProcessing,
    ) {
        // Given an actual building with baths with non-standard sizes and flowrates
        test_input.input["HotWaterDemand"]["Bath"] = json!({
            "main": {"ColdWaterSource": "mains water", "flowrate": 15.0, "size": 200.0},
            "ensuite": {"ColdWaterSource": "mains water", "flowrate": 8.0, "size": 150.0},
        });

        // When the corresponding notional building is created
        edit_bath_shower_other(&mut test_input).unwrap();

        // Then the baths are set to a size of 180mm and a flowrate of 12.0 l/min
        let notional_bath_flowrate = 12.;
        let notional_bath_size = 180.;
        let expected_bath = json!({
            "main": {
                "ColdWaterSource": "mains water",
                "flowrate": notional_bath_flowrate,
                "size": notional_bath_size,
            },
            "ensuite": {
                "ColdWaterSource": "mains water",
                "flowrate": notional_bath_flowrate,
                "size": notional_bath_size,
            },
        });

        assert_eq!(test_input.input["HotWaterDemand"]["Bath"], expected_bath);
    }

    #[rstest]
    fn test_remove_wwhrs_if_present(mut test_input: InputForProcessing) {
        test_input
            .set_wwhrs(json!({
                "main": {
                    "type": "WWHRS_Instantaneous",
                    "ColdWaterSource": "header tank",
                    "flow_rates": [5, 7, 9, 11, 13],
                    "system_a_efficiencies": [63, 54.9, 48.6, 43.6, 39.6],
                    "system_a_utilisation_factor": 0.972,
                }
            }))
            .unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
                "WWHRS": "main",
                "WWHRS_configuration": "A",
            }}))
            .unwrap();

        // When remove_wwhrs_if_present() is called
        remove_wwhrs_if_present(&mut test_input).unwrap();

        // Then the WWHRS is removed along with references to it in the Showers
        assert!(test_input.wwhrs().unwrap().is_none());
        let main_shower = test_input.showers().unwrap().unwrap().get("main").unwrap();
        assert!(main_shower.get("WWHRS").is_none());
        assert!(main_shower.get("WWHRS_Configuration").is_none());
    }

    #[rstest]
    fn test_remove_wwhrs_if_present_with_no_wwhrs(mut test_input: InputForProcessing) {
        test_input.remove_wwhrs().unwrap();
        let main_shower = json!({
        "main": {
            "type": "MixerShower",
            "flowrate": 8.0,
            "ColdWaterSource": "mains water"
        }});
        test_input.set_shower(main_shower.clone()).unwrap();

        // When remove_wwhrs_if_present() is called
        remove_wwhrs_if_present(&mut test_input).unwrap();

        // Then it has no impact
        assert!(test_input.wwhrs().unwrap().is_none());
        assert_eq!(
            test_input.showers().unwrap().unwrap(),
            main_shower.as_object().unwrap()
        );
    }

    #[rstest]
    fn test_add_wwhrs_adds_wwhrs_config_for_multistory_non_fee(mut test_input: InputForProcessing) {
        // Given an actual building with more that one story and multiple showers
        test_input.set_storeys_in_dwelling(2).unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
                "WWHRS": "main",
                "WWHRS_configuration": "A",
            },
            "ensuite": {"type": "MixerShower", "flowrate": 8.0, "ColdWaterSource": "mains water"},
            }))
            .unwrap();

        let cold_water_source_type = "mains water";

        // When the notional building's WWHRS is configured
        add_wwhrs(&mut test_input, cold_water_source_type, false, None).unwrap();

        // Then a WWHRS is added and the showers are updated to use it
        let expected_wwhrs: WasteWaterHeatRecovery = serde_json::from_value(json!({
            "Notional_Inst_WWHRS": {
               "ColdWaterSource": cold_water_source_type,
               "system_b_efficiencies": [50, 50],
               "flow_rates": [0.1, 100],
               "type": "WWHRS_Instantaneous",
               "system_b_utilisation_factor": 0.98,
               "system_a_efficiencies": [50, 50],
               "system_a_utilisation_factor": 0.98,
           }
        }))
        .unwrap();
        let actual_wwhrs = test_input.wwhrs().unwrap();
        assert_eq!(actual_wwhrs.unwrap(), expected_wwhrs);

        for shower_name in ["main", "ensuite"] {
            let shower = &test_input.input["HotWaterDemand"]["Shower"][shower_name];
            assert_eq!(shower["WWHRS"], "Notional_Inst_WWHRS");
            assert_eq!(shower["WWHRS_configuration"], "B");
        }
    }

    #[rstest]
    fn test_add_wwhrs_does_not_add_wwhrs_config_for_single_storey(
        mut test_input: InputForProcessing,
    ) {
        // Given an actual building with one story and multiple showers
        test_input.set_storeys_in_dwelling(1).unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
                "WWHRS": "main",
                "WWHRS_configuration": "A",
            },
            "ensuite": {"type": "MixerShower", "flowrate": 8.0, "ColdWaterSource": "mains water"},
            }))
            .unwrap();

        let cold_water_source_type = "mains water";

        // When the notional building's WWHRS is configured
        add_wwhrs(&mut test_input, cold_water_source_type, false, None).unwrap();

        // Then a WWHRS is not added and the showers are not updated to use it
        let showers = &test_input.input["HotWaterDemand"]["Shower"];
        assert_eq!(showers["main"]["WWHRS"], "main");
        assert_eq!(showers["main"]["WWHRS_configuration"], "A");
        assert!(showers["ensuite"].get("WWHRS").is_none());
        assert!(showers["ensuite"].get("WWHRS_configuration").is_none());
        assert!(test_input.wwhrs().unwrap().is_none());
    }

    #[rstest]
    fn test_add_wwhrs_does_not_add_wwhrs_config_for_fee(mut test_input: InputForProcessing) {
        // Given an actual building with more than one story and multiple showers
        test_input.set_storeys_in_dwelling(2).unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
                "WWHRS": "main",
                "WWHRS_configuration": "A",
            },
            "ensuite": {"type": "MixerShower", "flowrate": 8.0, "ColdWaterSource": "mains water"},
            }))
            .unwrap();

        let cold_water_source_type = "mains water";

        // When the notional building's WWHRS is configured with is_FEE True
        add_wwhrs(&mut test_input, cold_water_source_type, true, None).unwrap();

        // Then a WWHRS is not added and the showers are not updated to use it
        let showers = &test_input.input["HotWaterDemand"]["Shower"];
        assert_eq!(showers["main"]["WWHRS"], "main");
        assert_eq!(showers["main"]["WWHRS_configuration"], "A");
        assert!(showers["ensuite"].get("WWHRS").is_none());
        assert!(showers["ensuite"].get("WWHRS_configuration").is_none());
    }

    #[rstest]
    fn test_add_wwhrs_does_not_add_wwhrs_config_when_heat_network_present(
        mut test_input: InputForProcessing,
    ) {
        // Given a multi-storey dwelling on a sleeved DHN (notional uses HIU)
        test_input.set_storeys_in_dwelling(2).unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
            }}))
            .unwrap();
        let cold_water_source_type = "mains water";

        // When the notional building's WWHRS is configured
        add_wwhrs(
            &mut test_input,
            cold_water_source_type,
            false,
            HeatNetworkType::SleevedDhn.into(),
        )
        .unwrap();

        // Then no WWHRS is added because the notional building uses a HIU
        let shower_main = &test_input.input["HotWaterDemand"]["Shower"]["main"];

        assert!(test_input.wwhrs().unwrap().is_none());
        assert!(shower_main.get("WWHRS").is_none());
        assert!(shower_main.get("WWHRS_configuration").is_none());
    }

    #[rstest]
    fn test_add_wwhrs_does_not_add_wwhrs_config_when_communal_heat_network_present(
        mut test_input: InputForProcessing,
    ) {
        // Given a multi-storey dwelling on a communal heat network (notional uses HIU)
        test_input.set_storeys_in_dwelling(2).unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
            }}))
            .unwrap();
        let cold_water_source_type = "mains water";

        // When the notional building's WWHRS is configured
        add_wwhrs(
            &mut test_input,
            cold_water_source_type,
            false,
            HeatNetworkType::Communal.into(),
        )
        .unwrap();

        // Then no WWHRS is added because the notional building uses a HIU
        let shower_main = &test_input.input["HotWaterDemand"]["Shower"]["main"];

        assert!(test_input.wwhrs().unwrap().is_none());
        assert!(shower_main.get("WWHRS").is_none());
        assert!(shower_main.get("WWHRS_configuration").is_none());
    }

    #[rstest]
    fn test_add_wwhrs_adds_wwhrs_config_for_unsleeved_dhn(mut test_input: InputForProcessing) {
        // Given a multi-storey dwelling on an unsleeved DHN (notional uses heat pump)
        test_input.set_storeys_in_dwelling(2).unwrap();
        test_input
            .set_shower(json!({
            "main": {
                "type": "MixerShower",
                "flowrate": 8.0,
                "ColdWaterSource": "mains water",
            }}))
            .unwrap();
        let cold_water_source_type = "mains water";

        // When the notional building's WWHRS is configured
        add_wwhrs(
            &mut test_input,
            cold_water_source_type,
            false,
            HeatNetworkType::UnsleevedDhn.into(),
        )
        .unwrap();

        // Then WWHRS is added because the notional building uses a heat pump
        let shower_main = &test_input.input["HotWaterDemand"]["Shower"]["main"];

        assert!(test_input.wwhrs().unwrap().is_some());
        assert_eq!(shower_main["WWHRS"], "Notional_Inst_WWHRS");
        assert_eq!(shower_main["WWHRS_configuration"], "B");
    }

    #[rstest]
    fn test_calculate_daily_losses() {
        let cylinder_vol = 265.;
        let actual_daily_losses = calculate_daily_losses(cylinder_vol);
        let expected_daily_losses = 1.03685;
        assert_relative_eq!(
            actual_daily_losses,
            expected_daily_losses,
            max_relative = 1E-6
        );
    }

    #[rstest]
    fn test_edit_storagetank(mut test_input: InputForProcessing) {
        let cold_water_source_type = "mains water";
        let total_floor_area = calc_tfa(&test_input).unwrap();

        edit_storagetank(&mut test_input, cold_water_source_type, total_floor_area).unwrap();

        let expected_primary_pipework = json!([{
            "location": "internal",
            "internal_diameter_mm": 26.,
                "external_diameter_mm": 28.,
                "length": 2.5,
                "insulation_thermal_conductivity": 0.035,
                "insulation_thickness_mm": 35.,
                "surface_reflectivity": false,
                "pipe_contents": "water"
        }]);

        let expected_hotwater_source = json!({
            "hw cylinder": {
                "ColdWaterSource": cold_water_source_type,
                "HeatSource": {
                    "notional_HP": {
                        "heater_position": 0.1,
                        "name": "notional_HP",
                        "thermostat_position": 0.33,
                        "type": "HeatSourceWet"
                    }
                },
                "daily_losses": 0.46660029577109363,
                "type": "StorageTank",
                "volume": 80.0,
                "primary_pipework": expected_primary_pipework,
            }
        })
        .as_object()
        .unwrap()
        .clone();

        assert_eq!(
            test_input.hot_water_source().unwrap().clone(),
            expected_hotwater_source
        );
    }

    #[rstest]
    fn test_edit_primary_pipework_multistorey_flat_uses_gfa(mut test_input: InputForProcessing) {
        // A multi-storey flat: GroundFloorArea is 50 m², total floor area
        // would be larger if summed across storeys. The notional primary
        // pipework cap must follow ground-floor area only.
        test_input.input["General"]["build_type"] = json!("flat");
        test_input.input["General"]["storeys_in_dwelling"] = json!(2);
        test_input.input["GroundFloorArea"] = json!(50);
        test_input.input["HotWaterSource"]["hw cylinder"]
            .as_object_mut()
            .unwrap()
            .remove("primary_pipework");

        let primary_pipework = edit_primary_pipework(&test_input).unwrap();

        // 5 % of GroundFloorArea = 0.05 * 50 = 2.5 m. Using TFA would have
        // produced a larger length (the bug this test guards against).
        assert_eq!(primary_pipework.len(), 1);
        assert_eq!(primary_pipework[0].length, 2.5);
    }

    #[rstest]
    fn test_calc_daily_hw_demand(mut test_input: InputForProcessing, tfa: f64) {
        let cold_water_source_type = "mains water";

        // Add notional objects that affect HW demand calc
        edit_bath_shower_other(&mut test_input).unwrap();

        let daily_hwd = calc_daily_hw_demand(&mut test_input, tfa, cold_water_source_type);

        let expected_result = [
            4.494866624219392,
            3.6262929661140406,
            2.4792292219363525,
            7.396905949799487,
            2.334290833000372,
            8.938831222369114,
            4.218109245384848,
            3.2095837032274623,
            1.562913391249543,
            8.846662366836481,
            2.573896298797947,
            3.8158857819823955,
            1.8643761342051466,
            1.456499804780102,
            7.921422207721906,
            2.9833503486722512,
            4.217424343066319,
            8.086072907696455,
            4.14341306475027,
            5.363210797769194,
            4.51254160486555,
            4.535867190456099,
            2.7857687977141605,
            1.7560127175725972,
            10.333211623720878,
            2.0533256568949536,
            10.5846961515653,
            2.9116693757992294,
            6.246398935042146,
            1.6696701053184573,
            14.368589722493402,
            3.492087111231953,
            7.271874351886643,
            3.4529488454587005,
            12.843132653499712,
            4.392672154556575,
            1.6028771659496917,
            2.5058963927074895,
            2.075293843606148,
            2.949279475580221,
            8.392209203216268,
            7.314951072027724,
            3.8238937613049946,
            6.812712493984371,
            4.537127728764957,
            6.858233389853893,
            3.994128161632102,
            6.612136728233484,
            10.073004625703325,
            7.1389148991972755,
            1.5377879632668527,
            2.5192092256423533,
            3.5974699592273436,
            2.677722497971631,
            6.641600203287786,
            2.108183420048377,
            2.0324151238352606,
            4.5025717651118,
            1.6287189927962715,
            5.184027724364109,
            2.19733248287286,
            5.538684171666794,
            1.6808281306652284,
            5.413255340871867,
            2.5025554646129446,
            6.9674570352988034,
            4.018149967311069,
            3.598667197534451,
            2.2197290514730836,
            6.818451857176455,
            5.796189225222955,
            8.228509338739267,
            1.9635622695280748,
            4.990639078067053,
            11.805853818941651,
            7.793122367331328,
            4.50364508936643,
            8.379833734745256,
            3.308002750963755,
            5.125036944678628,
            5.620800284861811,
            6.976241946425853,
            9.280525199389762,
            6.879123493336726,
            3.7542978536142275,
            1.0782890932651108,
            7.152034085819479,
            5.7746999922120015,
            3.974351968369922,
            9.8172995461514,
            2.9545593496596627,
            5.318321839987381,
            3.3213819919472374,
            7.238785487773112,
            0.975438526348773,
            6.899913075148332,
            4.093954060788461,
            3.6626428865004845,
            3.448702673630278,
            2.836638476910602,
            4.504302459687092,
            5.004884482120907,
            1.280400852785038,
            9.635660153417774,
            2.3614201923456397,
            5.406887545426903,
            5.712984325530015,
            3.238066845393417,
            7.031250167915163,
            2.659608088311913,
            3.4249044366870596,
            1.7403514603158758,
            9.599864960640643,
            4.369113075109336,
            3.8042018874949823,
            4.28862554376783,
            9.206189309825808,
            3.6774875962929796,
            9.929521288784244,
            5.062516904173654,
            1.295233711655901,
            3.821798499477692,
            2.7132360178922594,
            4.1887507596892,
            3.0863014076672695,
            5.419182763235196,
            2.4073147138874753,
            4.213814051467208,
            1.4251763271057125,
            4.63864991810561,
            1.8216774464333805,
            7.563505390005953,
            3.555241721557862,
            4.493983266747359,
            3.6876604931200268,
            2.454316031896153,
            6.607387606094413,
            10.789087141425144,
            4.386150963483148,
            8.17494299730526,
            6.3198003788420865,
            11.467482765051136,
            4.791874341304538,
            5.37562364891179,
            9.059519529597852,
            3.3755152852188606,
            8.068627894939253,
            6.9919329467944324,
            4.175477039072181,
            7.184856058726582,
            7.431397132641212,
            3.2631899144907384,
            5.0699911933702815,
            2.544651729021151,
            6.080829912290311,
            3.258481663966277,
            3.2938506150971927,
            1.8260826000310022,
            2.7299288206743455,
            6.721088325137882,
            7.33598893338676,
            7.165401016525752,
            2.4629260392399206,
            2.822974223355313,
            4.03397696765668,
            7.1488374756688975,
            3.5278223212553437,
            1.6660138380568987,
            3.458555531243357,
            4.197013547018917,
            4.16975870859787,
            5.92569406100607,
            6.0765825253567565,
            6.185468819167943,
            1.6837093971173656,
            4.104228396783036,
            2.1451522407332986,
            5.200237362413139,
            2.084669219978378,
            2.143187834435002,
            2.3140330225844843,
            2.5126535024521788,
            4.292203829906608,
            6.2948386960261375,
            2.707084807447703,
            1.430079063200245,
            3.1398877317179585,
            4.624382313637398,
            2.1098013499095423,
            3.9693834315834158,
            2.918849367120602,
            1.7223877188894419,
            4.541829474747222,
            1.7027379387189652,
            1.7409058342821224,
            10.04221850422808,
            3.8320864374919834,
            2.8551701405557335,
            3.3985085530029173,
            2.6417203955118143,
            3.1546804210730217,
            3.4473648609972964,
            4.3394904975655955,
            1.8618334598784554,
            1.187119680626635,
            3.717930561076878,
            2.4231306986854895,
            4.0855931662787555,
            1.1110467622212452,
            3.0836645479450717,
            5.354812877175934,
            2.8584761392149347,
            3.7750089454569724,
            3.98317291735132,
            1.795715129859829,
            2.627605288805403,
            5.475886512190622,
            3.4271418225056154,
            2.891347603259713,
            5.552587133534232,
            5.9809436633734885,
            2.767071076874223,
            4.710760448075293,
            2.376717698170292,
            4.942802828102577,
            5.240223741773165,
            2.6791926869893503,
            2.4743683782040664,
            1.7379083377994877,
            5.778130144567433,
            7.40796487479293,
            2.0388630666174756,
            3.7782560363505686,
            2.0730543304536373,
            2.1948457120426,
            3.361267582386128,
            4.2629464057701245,
            6.293837552809108,
            3.843708413984395,
            3.4815545720306273,
            8.026655051714712,
            6.732224042552772,
            1.4786422506253278,
            3.359516228956052,
            5.051731271772764,
            10.37713698283845,
            1.5329362087999223,
            6.88186935703012,
            2.2867563460747355,
            3.9226812837455,
            3.930672254899223,
            3.0399623738750345,
            3.209364172407534,
            3.038123333541644,
            1.7884030890335403,
            6.617270158127451,
            5.154441339935476,
            7.98246376739204,
            9.132605777601148,
            5.78720448126317,
            5.631570198072755,
            3.7085584331780943,
            1.5882618579464969,
            6.8903268532947735,
            7.892748258525165,
            4.658811534172066,
            5.661286908072142,
            5.615893606452018,
            3.382501768861289,
            2.341364633783292,
            6.297894572250065,
            3.9511068446824225,
            1.878750671506351,
            8.770931877395236,
            7.543678969598928,
            2.968787917613602,
            6.133155615519703,
            5.0667191190575,
            3.5212090189137006,
            4.272327030053521,
            1.8181271956714553,
            1.2111424719202177,
            3.8362418637305393,
            1.6897828694837667,
            4.081067466294491,
            4.733604465939571,
            2.796815803783686,
            3.542465234414504,
            0.9548600743010305,
            2.270717485512143,
            3.850180844042854,
            3.7517662603259643,
            2.9551810686059867,
            5.147502087772008,
            2.4467917467578144,
            5.105007513097308,
            8.408655228616226,
            4.85494282282643,
            1.6886214201468253,
            3.2675270705264667,
            6.249263539064306,
            3.0273104135176405,
            3.7648099268073,
            8.321357616729175,
            6.922623016214074,
            1.678742522381662,
            2.631473336660425,
            1.9769260252425107,
            8.54513049934888,
            5.606712381312642,
            9.985899928272206,
            8.201676930097637,
            2.5269986968302973,
            8.642277130729743,
            3.817375807234058,
            5.305481369727255,
            8.292051764966633,
            4.4453842092352,
            4.349003461844681,
            6.000704722101477,
            4.543551953871819,
            6.260169356155205,
            3.3688153740004076,
            1.1431546305228522,
            5.498587072359388,
            2.703070385560106,
            3.9334169401183137,
            9.643230396608962,
            3.4603187156827,
            7.691852031027734,
            7.22790045250162,
            4.393578726180066,
            5.702737165028231,
            8.13349302370389,
            5.2583811234088245,
            3.546269300522664,
            3.506822851905734,
            8.301287815488369,
            4.300791041878211,
            7.151548010295572,
            3.9709462505155106,
            3.362464817847712,
            12.335701288090819,
            8.068138598813995,
            7.916480638467263,
            5.12202392506206,
            8.685405827800933,
            3.6092106401749424,
            5.91911663192843,
            9.953524458486692,
            4.472235413408162,
            5.318791897610933,
            5.917812338920986,
            10.195682092743064,
            14.794140247502456,
            12.38411860673397,
            2.1620234107802583,
            8.990615220538935,
            12.330847080589812,
            3.136419959075777,
            5.542427971288237,
            5.424116070862762,
            4.725295110261525,
            5.636891520110772,
            6.110105031454435,
        ];

        for (actual, expected) in daily_hwd.unwrap().iter().zip(expected_result.iter()) {
            assert_relative_eq!(actual, expected, max_relative = 1e-4)
        }
    }

    // this test does not exist in Python HEM
    #[rstest]
    fn test_remove_pv_diverter_if_present(mut test_input: InputForProcessing) {
        let diverter = json!({
            "StorageTank": "hw cylinder",
            "HeatSource": "immersion"
        });
        let energy_supply_key = ENERGY_SUPPLY_NAME_ELECTRICITY;
        let _ = test_input.add_diverter_to_energy_supply(energy_supply_key, diverter);

        remove_pv_diverter_if_present(&mut test_input).unwrap();
        let energy_supply = test_input
            .energy_supply_by_key(energy_supply_key)
            .unwrap()
            .unwrap();
        assert!(!energy_supply.contains_key("diverter"))
    }

    // this test does not exist in Python HEM
    #[rstest]
    fn test_remove_electric_battery_if_present(mut test_input: InputForProcessing) {
        let electric_battery = json!({
            "capacity": 5,
            "charge_discharge_efficiency_round_trip": 10,
            "battery_age": 2,
            "minimum_charge_rate_one_way_trip": 42,
            "maximum_charge_rate_one_way_trip": 43,
            "maximum_discharge_rate_one_way_trip": 44,
            "battery_location": "inside",
            "grid_charging_possible": false
        });
        let energy_supply_key = ENERGY_SUPPLY_NAME_ELECTRICITY;
        let _ =
            test_input.add_electric_battery_to_energy_supply(energy_supply_key, electric_battery);

        let _ = remove_electric_battery_if_present(&mut test_input);
        let energy_supply = test_input
            .energy_supply_by_key(energy_supply_key)
            .unwrap()
            .unwrap();
        assert!(!energy_supply.contains_key("ElectricBattery"));
    }

    #[rstest]
    fn test_edit_spacecoolsystem_updates_cooling_if_parto_active_cooling_required_is_true(
        mut test_input: InputForProcessing,
    ) {
        test_input.set_part_o_active_cooling_required(true).unwrap();
        let _ = edit_space_cool_system(&mut test_input);
        let space_cool_system = test_input.space_cool_system().unwrap().unwrap();

        for system in space_cool_system.values() {
            assert_eq!(system.get("efficiency").and_then(|v| v.as_f64()), Some(5.1));
            assert_eq!(
                system.get("frac_convective").and_then(|v| v.as_f64()),
                Some(0.95)
            );
            assert_eq!(
                system.get("EnergySupply").and_then(|v| v.as_str()),
                Some(ENERGY_SUPPLY_NAME_ELECTRICITY)
            );
        }
    }

    #[rstest]
    fn test_edit_spacecoolsystem_removes_cooling_if_parto_active_cooling_required_is_false(
        mut test_input: InputForProcessing,
    ) {
        test_input
            .set_part_o_active_cooling_required(false)
            .unwrap();
        let _ = edit_space_cool_system(&mut test_input);
        assert!(!test_input.root().unwrap().contains_key("SpaceCoolSystem"));
        assert!(!test_input.zone_node().unwrap()["whole dwelling"]
            .as_object()
            .unwrap()
            .contains_key("SpaceCoolSystem"));
    }

    // this test does not exist in Python HEM
    #[rstest]
    fn test_initialise_temperature_setpoints(mut test_input: InputForProcessing) {
        initialise_temperature_setpoints(&mut test_input).unwrap();

        let temp_setpoints = test_input.all_init_temp_setpoints().unwrap();

        for temp_setpoint in temp_setpoints {
            assert_eq!(temp_setpoint, Some(18.));
        }
    }

    #[rstest]
    fn test_add_solar_pv_house_only(mut test_input: InputForProcessing, is_fee: bool, tfa: f64) {
        let expected_result = json!({"PV1": {
                "EnergySupply": "mains elec",
                "orientation360": 180.,
                "peak_power": 4.444444444444445,
                "inverter_peak_power_ac": 3.68,
                "inverter_peak_power_dc": 3.68,
                "inverter_is_inside": false,
                "inverter_type": "optimised_inverter",
                "pitch": 45.,
                "type": "PhotovoltaicSystem",
                "ventilation_strategy": "moderately_ventilated",
                "shading": [],
                "base_height": 10.,
                "width": 6.324555320336759,
                "height": 3.1622776601683795
                }
        });

        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();

        let actual_result: IndexMap<String, PhotovoltaicSystem> =
            serde_json::from_value(json!(test_input.on_site_generation().unwrap().unwrap()))
                .unwrap();
        let expected_result: IndexMap<String, PhotovoltaicSystem> =
            serde_json::from_value(expected_result).unwrap();

        assert_eq!(actual_result, expected_result);
    }

    #[rstest]
    fn test_add_solar_pv_house_only_with_multiple_panels(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        test_input.input["OnSiteGeneration"] = json!({
            "PV1": {
                "EnergySupply": "mains elec",
                "orientation360": 180,
                "peak_power": 5.5,
                "inverter_peak_power_ac": 3.5,
                "inverter_peak_power_dc": 3.5,
                "inverter_type": "optimised_inverter",
                "inverter_is_inside": false,
                "pitch": 45,
                "type": "PhotovoltaicSystem",
                "ventilation_strategy": "moderately_ventilated",
                "shading": [],
                "base_height": 10,
                "width": 1,
                "height": 1,
            },
            "PV2": {
                "EnergySupply": "mains elec",
                "orientation360": 180,
                "peak_power": 7.5,
                "inverter_peak_power_ac": 5.5,
                "inverter_peak_power_dc": 5.5,
                "inverter_type": "optimised_inverter",
                "inverter_is_inside": false,
                "pitch": 45,
                "type": "PhotovoltaicSystem",
                "ventilation_strategy": "moderately_ventilated",
                "shading": [],
                "base_height": 10,
                "width": 1,
                "height": 1,
            },
        });

        let expected_result = json!({
            "PV1": {
                "EnergySupply": "mains elec",
                "orientation360": 180,
                "peak_power": 1.8803418803418803,
                // The dwelling's 9.0 kW of inverter, which is above the 3.68 kW minimum, divided
                // by panel capacity: 5.5 of the 13.0 kW of panels sit behind this array
                "inverter_peak_power_ac": 3.8076923076923075,
                "inverter_peak_power_dc": 3.8076923076923075,
                "inverter_type": "optimised_inverter",
                "inverter_is_inside": false,
                "pitch": 45,
                "type": "PhotovoltaicSystem",
                "ventilation_strategy": "moderately_ventilated",
                "shading": [],
                "base_height": 10,
                "width": 4.1137667560372115,
                "height": 2.0568833780186058,
            },
            "PV2": {
                "EnergySupply": "mains elec",
                "orientation360": 180,
                "peak_power": 2.5641025641025643,
                // The other 7.5 kW of the dwelling's panels, so the other 5.19 kW of its inverter
                "inverter_peak_power_ac": 5.192307692307692,
                "inverter_peak_power_dc": 5.192307692307692,
                "inverter_type": "optimised_inverter",
                "inverter_is_inside": false,
                "pitch": 45,
                "type": "PhotovoltaicSystem",
                "ventilation_strategy": "moderately_ventilated",
                "shading": [],
                "base_height": 10,
                "width": 4.803844614152615,
                "height": 2.4019223070763074,
            },
        });

        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();

        let actual_result: IndexMap<String, PhotovoltaicSystem> =
            serde_json::from_value(json!(test_input.on_site_generation().unwrap().unwrap()))
                .unwrap();
        let expected_result: IndexMap<String, PhotovoltaicSystem> =
            serde_json::from_value(expected_result).unwrap();

        assert_eq!(actual_result, expected_result);
    }

    #[rstest]
    fn test_add_solar_pv_house_only_with_inverter_peak_power_greater_than_min(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given a house with inverter peak power values in excess of 3.68 kW
        test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_ac"] = json!(4.0);
        test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_dc"] = json!(4.0);
        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();
        // Then the inverter peak power values are not modified
        assert_eq!(
            test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_ac"],
            json!(4.0)
        );
        assert_eq!(
            test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_dc"],
            json!(4.0)
        );
    }

    #[rstest]
    fn test_add_solar_pv_house_only_with_inverter_peak_power_less_than_min(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given a house with inverter peak power values in excess of 3.68 kW
        test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_ac"] = json!(3.0);
        test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_dc"] = json!(3.0);
        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();
        // Then the inverter peak power values are not modified
        assert_eq!(
            test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_ac"],
            json!(3.68)
        );
        assert_eq!(
            test_input.input["OnSiteGeneration"]["PV1"]["inverter_peak_power_dc"],
            json!(3.68)
        );
    }

    /// One PV array, as used by the inverter invariance test.
    fn pv_array(peak_power: f64, inverter_peak_power: f64) -> Value {
        json!({
            "EnergySupply": "mains elec",
            "orientation360": 180,
            "peak_power": peak_power,
            "inverter_peak_power_ac": inverter_peak_power,
            "inverter_peak_power_dc": inverter_peak_power,
            "inverter_type": "optimised_inverter",
            "inverter_is_inside": false,
            "pitch": 45,
            "type": "PhotovoltaicSystem",
            "ventilation_strategy": "moderately_ventilated",
            "shading": [],
            "base_height": 10,
            "width": 1,
            "height": 1,
        })
    }

    /// Return the notional's total AC and DC inverter capacity for a given actual PV.
    fn notional_inverter_capacity(
        arrays: Value,
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) -> (f64, f64) {
        test_input.input["OnSiteGeneration"] = arrays;

        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();
        let notional = &test_input.input["OnSiteGeneration"].as_object().unwrap();

        let mut ac_sum = Sum2::zero();
        let mut dc_sum = Sum2::zero();

        for array in notional.values() {
            let ac_val = array["inverter_peak_power_ac"].as_f64().unwrap();
            let dc_val = array["inverter_peak_power_dc"].as_f64().unwrap();

            ac_sum += ac_val;
            dc_sum += dc_val;
        }

        (ac_sum.sum(), dc_sum.sum())
    }

    #[rstest]
    fn test_notional_inverter_capacity_does_not_depend_on_how_arrays_are_split(
        test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given one dwelling's PV described two ways: as a single array, and split across two
        // arrays that sum to the same peak power and the same total inverter capacity. The arrays
        // are deliberately oversized on the DC side, at 8 kW of PV behind 6 kW of inverter, which
        // is an ordinary ratio in practice and is the case where the floor bites.
        let as_one_array = json!({"PV1": pv_array(8., 6.)});
        let as_two_arrays = json!({"PV1": pv_array(4., 3.), "PV2": pv_array(4., 3.)});

        // When the notional building's PV is determined for each
        let (one_array_ac, one_array_dc) =
            notional_inverter_capacity(as_one_array, test_input.clone(), is_fee, tfa);
        let (two_array_ac, two_array_dc) =
            notional_inverter_capacity(as_two_arrays, test_input, is_fee, tfa);

        // Then the notional is the same target either way. It must be neither easier nor harder to
        // comply because the actual dwelling used two inverters rather than one, so the notional's
        // inverter capacity has to follow the notional's own PV and not the actual's array count.
        assert_relative_eq!(two_array_ac, one_array_ac);
        assert_relative_eq!(two_array_dc, one_array_dc);
    }

    #[rstest]
    fn test_notional_inverter_capacity_is_divided_by_panel_capacity(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given a dwelling whose two arrays fall short of the 3.68 kW minimum together, and whose
        // panels are split one quarter to three quarters while its inverters are split evenly.
        // The two splits differ deliberately: dividing the notional's capacity by the actual's
        // inverter split would give both arrays 1.84 kW, leaving the 1 kW array heavily
        // over-inverted and the 3 kW array under-inverted
        let arrays = json!({"PV1": pv_array(1., 1.), "PV2": pv_array(3., 1.)});
        test_input.input["OnSiteGeneration"] = json!(arrays);

        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();

        // Then the dwelling is brought up to the minimum once, and that total is divided by the
        // panel capacity behind each array rather than by the actual dwelling's inverter split
        let notional = &test_input.input["OnSiteGeneration"];

        assert_relative_eq!(
            notional["PV1"]["inverter_peak_power_ac"].as_f64().unwrap(),
            0.92
        );
        assert_relative_eq!(
            notional["PV2"]["inverter_peak_power_ac"].as_f64().unwrap(),
            2.76
        );
        assert_relative_eq!(
            notional["PV1"]["inverter_peak_power_dc"].as_f64().unwrap(),
            0.92
        );
        assert_relative_eq!(
            notional["PV2"]["inverter_peak_power_dc"].as_f64().unwrap(),
            2.76
        );
        assert_relative_eq!(
            notional
                .as_object()
                .unwrap()
                .values()
                .map(|v| v["inverter_peak_power_ac"].as_f64().unwrap())
                .sum_with_accumulator::<Sum2<_>>(),
            3.68
        );
    }

    #[rstest]
    fn test_notional_puts_every_array_on_the_dwelling_ratio_of_panels_to_inverter(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given a dwelling whose arrays differ widely in size
        let arrays = json!({"PV1": pv_array(0.5, 2.), "PV2": pv_array(4.5, 2.)});
        test_input.input["OnSiteGeneration"] = json!(arrays);

        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();

        // Then every array carries the same panel capacity per kW of inverter, which is what makes
        // the notional's generation independent of how the arrays were divided: the core takes an
        // inverter's efficiency from its own load ratio, so equal ratios mean equal efficiencies,
        // and they are the ratio one inverter carrying all the panels would run at.
        // The ratio is of the notional's panels to the notional's inverter, so it takes the panel
        // scaling into account: this 50 m2 dwelling is allowed 4.4444 kW of panels, so the 5.0 kW
        // declared is scaled down to that, and 4.4444 over the dwelling's 4.0 kW of inverter is
        // 1.1111. Uniform scaling cannot disturb the uniformity of the ratio, which is the point
        let notional = &test_input.input["OnSiteGeneration"];

        for array in notional.as_object().unwrap().values() {
            assert_relative_eq!(
                array["peak_power"].as_f64().unwrap()
                    / array["inverter_peak_power_ac"].as_f64().unwrap(),
                1.1111111111111112
            );
            assert_relative_eq!(
                array["peak_power"].as_f64().unwrap()
                    / array["inverter_peak_power_dc"].as_f64().unwrap(),
                1.1111111111111112
            );
        }
    }

    #[rstest]
    fn test_notional_inverter_capacity_is_redivided_above_the_minimum(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given a dwelling whose arrays are each already above the 3.68 kW minimum, 5.0 kW of
        // inverter behind 4.0 kW of panels and 4.0 kW behind 6.0 kW, so the minimum binds neither
        // array nor the dwelling and only the division decides the result
        let arrays = json!({"PV1": pv_array(4., 5.), "PV2": pv_array(6., 4.)});
        test_input.input["OnSiteGeneration"] = json!(arrays);

        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();

        // Then the dwelling keeps its 9.0 kW total and the division follows panel capacity, which
        // is what holds every array at the dwelling's own panels-to-inverter ratio
        let notional = &test_input.input["OnSiteGeneration"];

        assert_relative_eq!(
            notional["PV1"]["inverter_peak_power_ac"].as_f64().unwrap(),
            3.6
        );
        assert_relative_eq!(
            notional["PV2"]["inverter_peak_power_ac"].as_f64().unwrap(),
            5.4
        );
        assert_relative_eq!(
            notional["PV1"]["inverter_peak_power_dc"].as_f64().unwrap(),
            3.6
        );
        assert_relative_eq!(
            notional["PV2"]["inverter_peak_power_dc"].as_f64().unwrap(),
            5.4
        );
        assert_relative_eq!(
            notional
                .as_object()
                .unwrap()
                .values()
                .map(|v| v["inverter_peak_power_ac"].as_f64().unwrap())
                .sum_with_accumulator::<Sum2<_>>(),
            9.
        );
    }

    #[rstest]
    fn test_notional_inverter_capacity_treats_the_ac_and_dc_channels_separately(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        // Given a dwelling below the minimum on its AC total, at 2.4 kW, and above it on its DC
        // total, at 4.0 kW, so the two channels cannot come out the same
        let mut arrays = json!({"PV1": pv_array(1., 1.2), "PV2": pv_array(3., 1.2)});
        for array in arrays.as_object_mut().unwrap().values_mut() {
            array["inverter_peak_power_dc"] = json!(2);
        }
        test_input.input["OnSiteGeneration"] = json!(arrays);

        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();

        // Then AC is brought up to the 3.68 kW minimum and divided by panel capacity, while DC
        // keeps the dwelling's own 4.0 kW total and is divided the same way
        let notional = &test_input.input["OnSiteGeneration"];

        assert_relative_eq!(
            notional["PV1"]["inverter_peak_power_ac"].as_f64().unwrap(),
            0.92
        );
        assert_relative_eq!(
            notional["PV2"]["inverter_peak_power_ac"].as_f64().unwrap(),
            2.76
        );
        assert_relative_eq!(
            notional["PV1"]["inverter_peak_power_dc"].as_f64().unwrap(),
            1.
        );
        assert_relative_eq!(
            notional["PV2"]["inverter_peak_power_dc"].as_f64().unwrap(),
            3.
        );
    }

    #[rstest]
    fn test_add_solar_pv_modifies_flats(
        mut test_input: InputForProcessing,
        is_fee: bool,
        tfa: f64,
    ) {
        let previous_on_site_generation = json!(test_input.on_site_generation().unwrap().unwrap());

        // Given a flat in a 15 storey building
        test_input.input["General"] = json!({
            "build_type": "flat",
            "storeys_in_building": 15,
            "storeys_in_dwelling": 1,
        });
        // When the notional building's PV is determined
        add_solar_pv(&mut test_input, is_fee, tfa).unwrap();
        // Then it differs from the actual
        let actual_on_site_generation = json!(test_input.on_site_generation().unwrap().unwrap());
        assert_ne!(previous_on_site_generation, actual_on_site_generation);

        let expected_on_site_generation = json!({
            "PV1": {
                "EnergySupply": "mains elec",
                "orientation360": 180,
                "peak_power": 0.9481481481481482,
                "inverter_peak_power_ac": 3.68,
                "inverter_peak_power_dc": 3.68,
                "inverter_type": "optimised_inverter",
                "inverter_is_inside": false,
                "pitch": 45,
                "type": "PhotovoltaicSystem",
                "ventilation_strategy": "moderately_ventilated",
                "shading": [],
                "base_height": 10,
                "width": 2.9211869733608857,
                "height": 1.4605934866804429,
            }
        });
        assert_eq!(expected_on_site_generation, actual_on_site_generation);
    }

    #[fixture]
    fn cold_water_source(test_input: InputForProcessing) -> String {
        test_input.input["ColdWaterSource"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .to_string()
    }

    #[fixture]
    fn canned_calc_design_capacity() -> Option<(IndexMap<ArcStr, f64>, f64)> {
        Some((
            serde_json::from_value(json!({"whole dwelling": 1})).unwrap(),
            1.,
        ))
    }

    #[rstest]
    fn test_non_sleeved_district_heat_network(
        mut test_input: InputForProcessing,
        cold_water_source: String,
        is_fee: bool,
        tfa: f64,
        canned_calc_design_capacity: Option<(IndexMap<ArcStr, f64>, f64)>,
    ) {
        // Given an unsleeved DHN network
        // When the notional heating system is created
        edit_space_heating_system(
            &mut test_input,
            &cold_water_source,
            tfa,
            HeatNetworkType::UnsleevedDhn.into(),
            &mut Default::default(),
            is_fee,
            canned_calc_design_capacity,
        )
        .unwrap();

        // Then a notional heat pump is created, not a heat network
        let expected_heat_source_wet: IndexMap<String, HeatSourceWetDetails> =
            serde_json::from_value(json!(
             {
                "notional_HP": {
                    "EnergySupply": "mains elec",
                    "backup_ctrl_type": "TopUp",
                    "min_modulation_rate_35": 0.4,
                    "min_modulation_rate_55": 0.4,
                    "min_temp_diff_flow_return_for_hp_to_operate": 0,
                    "modulating_control": true,
                    "power_crankcase_heater": 0.01,
                    "power_heating_circ_pump": 1.03 * 0.003,
                    "power_max_backup": 3,
                    "power_off": 0,
                    "power_source_circ_pump": 0.01,
                    "power_standby": 0.01,
                    "sink_type": "Water",
                    "source_type": "OutsideAir",
                    "temp_lower_operating_limit": -10,
                    "temp_return_feed_max": 60,
                    "test_data_EN14825": [
                        {
                            "capacity": 1.00,
                            "cop": 2.79,
                            "design_flow_temp": 35,
                            "temp_outlet": 34,
                            "temp_source": -7,
                            "temp_test": -7,
                            "test_letter": "A",
                        },
                        {
                            "capacity": 0.62,
                            "cop": 4.29,
                            "design_flow_temp": 35,
                            "temp_outlet": 30,
                            "temp_source": 2,
                            "temp_test": 2,
                            "test_letter": "B",
                        },
                        {
                            "capacity": 0.55,
                            "cop": 5.91,
                            "design_flow_temp": 35,
                            "temp_outlet": 27,
                            "temp_source": 7,
                            "temp_test": 7,
                            "test_letter": "C",
                        },
                        {
                            "capacity": 0.47,
                            "cop": 8.02,
                            "design_flow_temp": 35,
                            "temp_outlet": 24,
                            "temp_source": 12,
                            "temp_test": 12,
                            "test_letter": "D",
                        },
                        {
                            "capacity": 1.05,
                            "cop": 2.49,
                            "design_flow_temp": 35,
                            "temp_outlet": 35,
                            "temp_source": -10,
                            "temp_test": -10,
                            "test_letter": "F",
                        },
                        {
                            "capacity": 0.99,
                            "cop": 2.03,
                            "design_flow_temp": 55,
                            "temp_outlet": 52,
                            "temp_source": -7,
                            "temp_test": -7,
                            "test_letter": "A",
                        },
                        {
                            "capacity": 0.60,
                            "cop": 3.12,
                            "design_flow_temp": 55,
                            "temp_outlet": 42,
                            "temp_source": 2,
                            "temp_test": 2,
                            "test_letter": "B",
                        },
                        {
                            "capacity": 0.49,
                            "cop": 4.41,
                            "design_flow_temp": 55,
                            "temp_outlet": 36,
                            "temp_source": 7,
                            "temp_test": 7,
                            "test_letter": "C",
                        },
                        {
                            "capacity": 0.51,
                            "cop": 6.30,
                            "design_flow_temp": 55,
                            "temp_outlet": 30,
                            "temp_source": 12,
                            "temp_test": 12,
                            "test_letter": "D",
                        },
                        {
                            "capacity": 1.03,
                            "cop": 1.87,
                            "design_flow_temp": 55,
                            "temp_outlet": 55,
                            "temp_source": -10,
                            "temp_test": -10,
                            "test_letter": "F",
                        },
                    ],
                    "time_constant_onoff_operation": 120,
                    "time_delay_backup": 1,
                    "type": "HeatPump",
                    "var_flow_temp_ctrl_during_test": true,
                }
            }))
            .unwrap();
        let actual_heat_source_wet: IndexMap<String, HeatSourceWetDetails> =
            serde_json::from_value(test_input.input["HeatSourceWet"].clone()).unwrap();
        assert_eq!(actual_heat_source_wet, expected_heat_source_wet);

        let expected_hot_water_source = json!({
            "hw cylinder": {
                "ColdWaterSource": &cold_water_source,
                "HeatSource": {
                    "notional_HP": {
                        "heater_position": 0.1,
                        "name": "notional_HP",
                        "thermostat_position": 0.33,
                        "type": "HeatSourceWet",
                    }
                },
                "daily_losses": 0.46660029577109363,
                "type": "StorageTank",
                "volume": 80.0,
                "primary_pipework": [
                    {
                        "external_diameter_mm": 28.,
                        "insulation_thermal_conductivity": 0.035,
                        "insulation_thickness_mm": 35.,
                        "internal_diameter_mm": 26.,
                        "length": 2.5,
                        "location": "internal",
                        "pipe_contents": "water",
                        "surface_reflectivity": false,
                    }
                ],
            }
        });
        let actual_hot_water_source = &test_input.input["HotWaterSource"];
        assert_eq!(actual_hot_water_source, &expected_hot_water_source);

        // And the SpaceHeatSystem is replaced with a notional one
        assert_eq!(
            test_input.input["Zone"]["whole dwelling"]["SpaceHeatSystem"]
                .as_str()
                .unwrap(),
            "whole dwelling_SpaceHeatSystem_Notional"
        );

        let expected_space_heat_system: IndexMap<String, SpaceHeatSystemDetails> =
            serde_json::from_value(json!({
                "whole dwelling_SpaceHeatSystem_Notional": {
                    "type": "WetDistribution",
                    "thermal_mass": 0.028777777777777777,
                    "emitters": [
                        {
                            "c": 0.0199927250791513,
                            "frac_convective": 0.7,
                            "n": 1.34,
                            "wet_emitter_type": "radiator",
                        }
                    ],
                    "temp_diff_emit_dsgn": 5,
                    "variable_flow": false,
                    "HeatSource": {"name": "notional_HP"},
                    "ecodesign_controller": {
                        "ecodesign_control_class": 2,
                        "max_outdoor_temp": 20,
                        "min_flow_temp": 21,
                        "min_outdoor_temp": 0,
                    },
                    "Control": "HeatingPattern_Null",
                    "design_flow_temp": 45,
                    "design_flow_rate": 12,
                    "Zone": "whole dwelling",
                    "pipework": [],
                }
            }))
            .unwrap();
        let actual_space_heat_system: IndexMap<String, SpaceHeatSystemDetails> =
            serde_json::from_value(test_input.input["SpaceHeatSystem"].clone()).unwrap();
        assert_eq!(actual_space_heat_system, expected_space_heat_system);
    }

    #[rstest]
    fn test_heat_network_rebuild_keeps_the_electricity_supply_export_limit(
        mut test_input: InputForProcessing,
        cold_water_source: String,
    ) {
        // Given an actual dwelling on a heat network whose electricity supply carries a
        // DNO export limit
        test_input.input["EnergySupply"]["mains elec"]["is_export_capable"] = json!(true);
        test_input.input["EnergySupply"]["mains elec"]["power_limit_export"] = json!(3);
        test_input.input["EnergySupply"]["custom_1"] =
            json!({"fuel": "custom", "is_export_capable": false});

        let mut custom_energy_factors: IndexMap<ArcStr, CustomEnergySourceFactor> =
            serde_json::from_value(json!({
                "custom_1": {
                    "Emissions Factor kgCO2e/kWh": 1,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 1,
                    "Primary Energy Factor kWh/kWh delivered": 1,
                }
            }))
            .unwrap();

        // When the notional heat network supply replaces the actual custom supplies
        edit_add_heatnetwork_heating(
            &mut test_input,
            &cold_water_source,
            &mut custom_energy_factors,
            false,
        )
        .unwrap();

        // Then the electricity supply keeps its export limit through the rebuild
        assert_relative_eq!(
            test_input.input["EnergySupply"]["mains elec"]["power_limit_export"]
                .as_f64()
                .unwrap(),
            3.
        );
        // And the notional heat network supply gains none, since it cannot export
        assert_eq!(
            test_input.input["EnergySupply"]["_notional_heat_network"],
            json!({"fuel": "custom", "is_export_capable": false})
        );
    }

    #[rstest]
    fn test_sleeved_dhn_heat_network(
        mut test_input: InputForProcessing,
        cold_water_source: String,
        is_fee: bool,
        tfa: f64,
        canned_calc_design_capacity: Option<(IndexMap<ArcStr, f64>, f64)>,
    ) {
        let mut custom_energy_factors: IndexMap<ArcStr, CustomEnergySourceFactor> =
            serde_json::from_value(json!({
                "custom_1": {
                    "Emissions Factor kgCO2e/kWh": 1,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 1,
                    "Primary Energy Factor kWh/kWh delivered": 1,
                },
                "custom_2": {
                    "Emissions Factor kgCO2e/kWh": 0.5,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 0.5,
                    "Primary Energy Factor kWh/kWh delivered": 0.5,
                },
            }))
            .unwrap();

        // When the notional heating system is created
        edit_space_heating_system(
            &mut test_input,
            &cold_water_source,
            tfa,
            HeatNetworkType::SleevedDhn.into(),
            &mut custom_energy_factors,
            is_fee,
            canned_calc_design_capacity,
        )
        .unwrap();
        // Then the heating system created is a heat network with an HIU

        let expected_heat_source_wet: IndexMap<String, HeatSourceWetDetails> =
            serde_json::from_value(json!({
                "notionalHIU": {
                    "type": "HIU",
                    "EnergySupply": "_notional_heat_network",
                    "power_max": 45,
                    "HIU_daily_loss": 0.8,
                    "building_level_distribution_losses": 0,
                }
            }))
            .unwrap();
        let actual_heat_source_wet: IndexMap<String, HeatSourceWetDetails> =
            serde_json::from_value(test_input.input["HeatSourceWet"].clone()).unwrap();
        assert_eq!(actual_heat_source_wet, expected_heat_source_wet);

        let expected_hot_water_source: IndexMap<String, HotWaterSourceDetails> =
            serde_json::from_value(json!({
                "hw cylinder": {
                    "type": "HIU",
                    "ColdWaterSource": &cold_water_source,
                    "HeatSourceWet": "notionalHIU",
                }
            }))
            .unwrap();
        let actual_hot_water_source: IndexMap<String, HotWaterSourceDetails> =
            serde_json::from_value(test_input.input["HotWaterSource"].clone()).unwrap();
        assert_eq!(actual_hot_water_source, expected_hot_water_source);

        // And the SpaceHeatSystem is replaced with a notional one
        assert_eq!(
            test_input.input["Zone"]["whole dwelling"]["SpaceHeatSystem"]
                .as_str()
                .unwrap(),
            "whole dwelling_SpaceHeatSystem_Notional"
        );
        let expected_space_heat_system: IndexMap<String, SpaceHeatSystemDetails> =
            serde_json::from_value(json!({
                "whole dwelling_SpaceHeatSystem_Notional": {
                    "type": "WetDistribution",
                    "thermal_mass": 0.014388888888888889,
                    "emitters": [
                        {
                            "c": 0.00999636253957565,
                            "frac_convective": 0.7,
                            "n": 1.34,
                            "wet_emitter_type": "radiator",
                        }
                    ],
                    "temp_diff_emit_dsgn": 20,
                    "variable_flow": false,
                    "HeatSource": {"name": "notionalHIU"},
                    "ecodesign_controller": {"ecodesign_control_class": 1},
                    "Control": "HeatingPattern_Null",
                    "design_flow_temp": 55,
                    "design_flow_rate": 8,
                    "Zone": "whole dwelling",
                    "pipework": [],
                }
            }))
            .unwrap();
        let actual_space_heat_system: IndexMap<String, SpaceHeatSystemDetails> =
            serde_json::from_value(test_input.input["SpaceHeatSystem"].clone()).unwrap();
        assert_eq!(actual_space_heat_system, expected_space_heat_system);

        // And the custom energy factors have the notional heat network has
        // the mean factors of the actual custom supplies
        let expected_custom_energy_factors: IndexMap<ArcStr, CustomEnergySourceFactor> =
            serde_json::from_value(json!({
                "_notional_heat_network": {
                    "Emissions Factor kgCO2e/kWh": 0.75,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 0.75,
                    "Primary Energy Factor kWh/kWh delivered": 0.75,
                }
            }))
            .unwrap();
        assert_eq!(custom_energy_factors, expected_custom_energy_factors);

        // And the notional custom EnergySupply is added
        assert_eq!(
            test_input.input["EnergySupply"]["_notional_heat_network"].clone(),
            json!({"fuel": "custom", "is_export_capable": false})
        );

        // And the original custom EnergySupply is removed
        assert!(!test_input.input["EnergySupply"]
            .as_object()
            .unwrap()
            .contains_key("custom_1"));
    }

    #[rstest]
    fn test_communal_heat_network(
        mut test_input: InputForProcessing,
        cold_water_source: String,
        is_fee: bool,
        tfa: f64,
        canned_calc_design_capacity: Option<(IndexMap<ArcStr, f64>, f64)>,
    ) {
        let mut custom_energy_factors: IndexMap<ArcStr, CustomEnergySourceFactor> =
            serde_json::from_value(json!({
                "custom_1": {
                    "Emissions Factor kgCO2e/kWh": 1,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 1,
                    "Primary Energy Factor kWh/kWh delivered": 1,
                }
            }))
            .unwrap();
        test_input.input["HeatSourceWet"] = json!( {
            "HeatNetwork": {
                "type": "HIU",
                "EnergySupply": "custom_1",
                "power_max": 3.0,
                "HIU_daily_loss": 0.8,
                "building_level_distribution_losses": 62,
                "is_heat_network": true,
                "heat_network_type": "communal",
            }
        });
        test_input.input["EnergySupply"]["custom_1"] =
            json!({"is_export_capable": false, "fuel": "custom"});

        // When the notional heating system is created
        let heat_network_type =
            test_input.input["HeatSourceWet"]["HeatNetwork"]["heat_network_type"].clone();
        edit_space_heating_system(
            &mut test_input,
            &cold_water_source,
            tfa,
            serde_json::from_value(heat_network_type).unwrap(),
            &mut custom_energy_factors,
            is_fee,
            canned_calc_design_capacity,
        )
        .unwrap();

        // Then the heating system created is a heat network with a HIU

        let expected_heat_source_wet: IndexMap<String, HeatSourceWetDetails> =
            serde_json::from_value(json!({
                "notionalHIU": {
                    "type": "HIU",
                    "EnergySupply": "_notional_heat_network",
                    "power_max": 45,
                    "HIU_daily_loss": 0.8,
                    "building_level_distribution_losses": 0,
                }
            }))
            .unwrap();
        let actual_heat_source_wet: IndexMap<String, HeatSourceWetDetails> =
            serde_json::from_value(test_input.input["HeatSourceWet"].clone()).unwrap();
        assert_eq!(actual_heat_source_wet, expected_heat_source_wet);

        let expected_hot_water_source: IndexMap<String, HotWaterSourceDetails> =
            serde_json::from_value(json!({
                "hw cylinder": {
                    "type": "HIU",
                    "ColdWaterSource": &cold_water_source,
                    "HeatSourceWet": "notionalHIU",
                }
            }))
            .unwrap();
        let actual_hot_water_source: IndexMap<String, HotWaterSourceDetails> =
            serde_json::from_value(test_input.input["HotWaterSource"].clone()).unwrap();
        assert_eq!(actual_hot_water_source, expected_hot_water_source);

        // And the SpaceHeatSystem is replaced with a notional one
        assert_eq!(
            test_input.input["Zone"]["whole dwelling"]["SpaceHeatSystem"]
                .as_str()
                .unwrap(),
            "whole dwelling_SpaceHeatSystem_Notional"
        );
        let expected_space_heat_system: IndexMap<String, SpaceHeatSystemDetails> =
            serde_json::from_value(json!({
                "whole dwelling_SpaceHeatSystem_Notional": {
                    "type": "WetDistribution",
                    "thermal_mass": 0.014388888888888889,
                    "emitters": [
                        {
                            "c": 0.00999636253957565,
                            "frac_convective": 0.7,
                            "n": 1.34,
                            "wet_emitter_type": "radiator",
                        }
                    ],
                    "temp_diff_emit_dsgn": 20,
                    "variable_flow": false,
                    "HeatSource": {"name": "notionalHIU"},
                    "ecodesign_controller": {"ecodesign_control_class": 1},
                    "Control": "HeatingPattern_Null",
                    "design_flow_temp": 55,
                    "design_flow_rate": 8,
                    "Zone": "whole dwelling",
                    "pipework": [],
                }
            }))
            .unwrap();
        let actual_space_heat_system: IndexMap<String, SpaceHeatSystemDetails> =
            serde_json::from_value(test_input.input["SpaceHeatSystem"].clone()).unwrap();
        assert_eq!(actual_space_heat_system, expected_space_heat_system);

        // And the custom energy factors have the standardised factors of a communal system
        let expected_custom_energy_factors: IndexMap<ArcStr, CustomEnergySourceFactor> =
            serde_json::from_value(json!({
                "_notional_heat_network": {
                    "Emissions Factor kgCO2e/kWh": 0.033,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 0.033,
                    "Primary Energy Factor kWh/kWh delivered": 0.75,
                }
            }))
            .unwrap();
        assert_eq!(custom_energy_factors, expected_custom_energy_factors);

        // And the notional custom EnergySupply is added
        assert_eq!(
            test_input.input["EnergySupply"]["_notional_heat_network"].clone(),
            json!({"fuel": "custom", "is_export_capable": false})
        );

        // And the original custom EnergySupply is removed
        assert!(!test_input.input["EnergySupply"]
            .as_object()
            .unwrap()
            .contains_key("custom_1"));
    }

    #[rstest]
    fn test_flat_uses_notional_building_level_losses(
        mut test_input: InputForProcessing,
        cold_water_source: String,
        tfa: f64,
        is_fee: bool,
        canned_calc_design_capacity: Option<(IndexMap<ArcStr, f64>, f64)>,
    ) {
        // Given a flat (building-level distribution losses apply to flats only)
        test_input.input["General"]["build_type"] = json!("flat");
        let mut custom_energy_factors: IndexMap<ArcStr, CustomEnergySourceFactor> =
            serde_json::from_value(json!({
                "custom_1": {
                    "Emissions Factor kgCO2e/kWh": 1,
                    "Emissions Factor kgCO2e/kWh including out-of-scope emissions": 1,
                    "Primary Energy Factor kWh/kWh delivered": 1,
                }
            }))
            .unwrap();

        // When the notional heating system is created
        edit_space_heating_system(
            &mut test_input,
            &cold_water_source,
            tfa,
            HeatNetworkType::SleevedDhn.into(),
            &mut custom_energy_factors,
            is_fee,
            canned_calc_design_capacity,
        )
        .unwrap();

        // Then the notional HIU uses the flat building-level loss value of 62
        assert_eq!(
            test_input.input["HeatSourceWet"]["notionalHIU"]["building_level_distribution_losses"]
                .as_f64()
                .unwrap(),
            62.
        );
    }

    #[rstest]
    fn test_actual_with_centralised_mechanical_ventilation_system(
        mut test_input: InputForProcessing,
    ) {
        // Given a dwelling with two wet rooms and a Centralised continuous MEV
        test_input.input["InfiltrationVentilation"]["MechanicalVentilation"] = json!({
            "mechvent1": {
                "vent_type": "Centralised continuous MEV",
                "measured_fan_power": 12.26,
                "measured_air_flow_rate": 37.,
                "EnergySupply": "mains elec",
                "design_outdoor_air_flow_rate": 80.,
                "mid_height_air_flow_path": 1.5,
                "orientation360": 90.,
                "pitch": 60.,
            }
        });
        let minimum_air_flow_rate = 100.;
        let minimum_vent_area = 200.;
        let minimum_vent_count = 4;

        // When the notional infiltration ventilation preprocessing is applied
        edit_infiltration_ventilation(
            &mut test_input,
            minimum_air_flow_rate,
            minimum_vent_area,
            minimum_vent_count,
        )
        .unwrap();

        // Then two dMEVs are created in the notional with numbered vent names
        let expected_mech_vent = json!({
            "Decentralised_Continuous_MEV_0": {
                "sup_air_flw_ctrl": "ODA",
                "sup_air_temp_ctrl": "NO_CTRL",
                "vent_type": "Decentralised continuous MEV",
                "SFP": 0.15,
                "EnergySupply": "mains elec",
                "design_outdoor_air_flow_rate": 50.0,
                "mid_height_air_flow_path": 2.25,
                "orientation360": 90.,
                "pitch": 90.,
            },
            "Decentralised_Continuous_MEV_1": {
                "sup_air_flw_ctrl": "ODA",
                "sup_air_temp_ctrl": "NO_CTRL",
                "vent_type": "Decentralised continuous MEV",
                "SFP": 0.15,
                "EnergySupply": "mains elec",
                "design_outdoor_air_flow_rate": 50.0,
                "mid_height_air_flow_path": 1.25,
                "orientation360": 0.,
                "pitch": 90.,
            },
        });
        let actual_mech_vent =
            test_input.input["InfiltrationVentilation"]["MechanicalVentilation"].clone();
        assert_eq!(actual_mech_vent, expected_mech_vent);
    }

    #[rstest]
    fn test_actual_with_decentralised_mechanical_ventilation_system(
        mut test_input: InputForProcessing,
    ) {
        // Given a dwelling with two wet rooms and a Decentralised continuous MEV
        test_input.input["InfiltrationVentilation"]["MechanicalVentilation"] = json!({
            "mechvent1": {
                "vent_type": "Decentralised continuous MEV",
                "SFP": 0.15,
                "EnergySupply": "mains elec",
                "design_outdoor_air_flow_rate": 50,
                "mid_height_air_flow_path": 1.25,
                "orientation360": 0,
                "pitch": 90,
            }
        });
        let minimum_air_flow_rate = 100.;
        let minimum_vent_area = 200.;
        let minimum_vent_count = 4;

        // When the notional infiltration ventilation preprocessing is applied
        edit_infiltration_ventilation(
            &mut test_input,
            minimum_air_flow_rate,
            minimum_vent_area,
            minimum_vent_count,
        )
        .unwrap();

        // Then two dMEVs are created in the notional with numbered vent names
        let expected_mech_vent = json!({
            "Decentralised_Continuous_MEV_0": {
                "sup_air_flw_ctrl": "ODA",
                "sup_air_temp_ctrl": "NO_CTRL",
                "vent_type": "Decentralised continuous MEV",
                "SFP": 0.15,
                "EnergySupply": "mains elec",
                "design_outdoor_air_flow_rate": 50.0,
                "mid_height_air_flow_path": 2.25,
                "orientation360": 90.,
                "pitch": 90.,
            },
            "Decentralised_Continuous_MEV_1": {
                "sup_air_flw_ctrl": "ODA",
                "sup_air_temp_ctrl": "NO_CTRL",
                "vent_type": "Decentralised continuous MEV",
                "SFP": 0.15,
                "EnergySupply": "mains elec",
                "design_outdoor_air_flow_rate": 50.0,
                "mid_height_air_flow_path": 1.25,
                "orientation360": 0.,
                "pitch": 90.,
            },
        });
        let actual_mech_vent =
            test_input.input["InfiltrationVentilation"]["MechanicalVentilation"].clone();

        assert_eq!(actual_mech_vent, expected_mech_vent);
    }
}
