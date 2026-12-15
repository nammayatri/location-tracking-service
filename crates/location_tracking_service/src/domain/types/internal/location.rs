/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/
use chrono::{DateTime, Utc};
use serde::{de, Deserialize, Deserializer, Serialize};
use shared::tools::logger::*;
use std::str::FromStr;

use crate::common::types::*;

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct NearbyDriversRequest {
    pub lat: Latitude,
    pub lon: Longitude,
    #[serde(default, deserialize_with = "deserialize_known_vehicle_types")]
    pub vehicle_type: Option<Vec<VehicleType>>,
    pub radius: Radius,
    pub merchant_id: MerchantId,
    pub group_id: Option<String>,
    pub group_id2: Option<String>,
    pub search_try_id: Option<String>,
}

/// Deserializes `vehicleType`, skipping entries this build does not know about. The caller's
/// vehicle variant enum is extended independently of ours, so a single new variant must not
/// fail the whole driver search -- unknown entries are logged and dropped. A list whose entries
/// are *all* unknown is an error instead, since `None` here means "search every vehicle type"
/// and silently widening the search would return the wrong driver pool.
fn deserialize_known_vehicle_types<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<VehicleType>>, D::Error>
where
    D: Deserializer<'de>,
{
    let Some(raw) = Option::<Vec<String>>::deserialize(deserializer)? else {
        return Ok(None);
    };

    let mut known = Vec::with_capacity(raw.len());
    let mut unknown = Vec::new();
    for vehicle_type in &raw {
        match VehicleType::from_str(vehicle_type) {
            Ok(vehicle_type) => known.push(vehicle_type),
            Err(_) => unknown.push(vehicle_type.as_str()),
        }
    }

    if !unknown.is_empty() {
        warn!(
            "Ignoring unknown vehicleType in nearby request : {:?}",
            unknown
        );
    }

    if known.is_empty() && !raw.is_empty() {
        return Err(de::Error::custom(format!(
            "unknown variant(s) {:?}, no known vehicleType left in request",
            unknown
        )));
    }

    Ok(Some(known))
}

pub type NearbyDriverResponse = Vec<DriverLocationDetail>;

/// Request body for GET /internal/drivers/nearby/tag. Same shape as
/// `NearbyDriversRequest` but scoped by an ops-assigned cohort tag (e.g.
/// "MAHILA_SHAKTI") instead of vehicle_type — searches the dedicated per-tag GEO
/// buckets populated by the drainer for drivers currently matched against that
/// tag (see `get_matched_cohort_tags`, derived from `driver-pool-data`).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct NearbyDriversByTagRequest {
    pub lat: Latitude,
    pub lon: Longitude,
    pub tag: String,
    pub radius: Radius,
    pub merchant_id: MerchantId,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct GetDriversLocationRequest {
    pub driver_ids: Vec<DriverId>,
}

pub type GetDriversLocationResponse = Vec<DriverLocationDetail>;

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RideDetailsApiEntity {
    pub ride_id: RideId,
    pub ride_status: RideStatus,
    pub ride_info: Option<RideInfo>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DriverLocationDetail {
    pub driver_id: DriverId,
    pub lat: Latitude,
    pub lon: Longitude,
    pub coordinates_calculated_at: TimeStamp,
    pub created_at: TimeStamp,
    pub updated_at: TimeStamp,
    pub merchant_id: MerchantId,
    pub group_id: Option<String>,
    pub group_id2: Option<String>,
    pub bear: Option<Direction>,
    pub ride_details: Option<RideDetailsApiEntity>,
    pub vehicle_type: Option<VehicleType>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DriverBlockTillRequest {
    pub merchant_id: MerchantId,
    pub driver_id: DriverId,
    pub block_till: TimeStamp,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CrowdsourcedBusLocationReq {
    pub gtfs_id: String,
    pub vehicle_no: String,
    #[serde(default)]
    pub route_code: Option<String>,
    #[serde(default)]
    pub trip_id: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub timestamp: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub enum TrackVehicleRequest {
    RouteCode(String),
    TripCodes(Vec<String>),
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TrackVehicleResponse {
    pub vehicle_number: String,
    pub vehicle_info: VehicleTrackingInfo,
}

/// A single cached special location entry (debug).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CachedSpecialLocationEntry {
    pub id: String,
    pub is_queue_enabled: bool,
    pub is_open_market_enabled: bool,
}

/// Group of cached special locations per city (debug).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CachedSpecialLocationCityGroup {
    pub merchant_operating_city_id: String,
    pub count: usize,
    pub special_locations: Vec<CachedSpecialLocationEntry>,
}

/// Response for GET /internal/special-locations/cached
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CachedSpecialLocationsResponse {
    pub total_count: usize,
    pub cities: Vec<CachedSpecialLocationCityGroup>,
}

/// Response for GET /internal/special-locations/{special_location_id}/drivers
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SpecialLocationDriversResponse {
    pub driver_ids: Vec<DriverId>,
}

pub type TrackVehiclesResponse = Vec<TrackVehicleResponse>;

/// Response for GET /internal/special-locations/{special_location_id}/queue/drivers/{driver_id}/position
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DriverQueuePositionResponse {
    pub queue_position_range: Option<(u64, u64)>,
    pub queue_size: u64,
}

/// Request body for POST manual queue add
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ManualQueueAddRequest {
    pub queue_position: u64, // 1-indexed desired position
}

/// Request body for DELETE manual queue remove. Optional — callers that don't
/// send a body get `exit:manual` in the rank-history hash; callers that do
/// get `exit:manual:<reason>` so the timeline shows *why* the operator pulled
/// the driver (e.g. wrong queue, complaint, fraud).
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ManualQueueRemoveRequest {
    pub reason: Option<String>,
}

/// One event from the per-driver rank-history list. `value` is the raw event
/// string — see `driver_queue_rank_history_key` doc for the format.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DriverQueueHistoryEvent {
    pub timestamp: f64,
    pub value: String,
}

/// Snapshot of the tracking state alongside the historical timeline.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DriverQueueTrackingSnapshot {
    pub special_location_id: String,
    pub vehicle_type: String,
    pub consecutive_exit_pings: u32,
    pub last_recorded_rank: Option<u64>,
}

/// Response for GET /internal/drivers/{merchant_id}/{driver_id}/queue-history.
/// `events` is ordered newest-first (LPUSH head order in the underlying Redis
/// list) — index 0 is the most recent state change.
/// Bounded by `RANK_HISTORY_TTL_SECS` (2h) — events older than that are not
/// returned because Redis has already expired them.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DriverQueueHistoryResponse {
    pub tracking_state: Option<DriverQueueTrackingSnapshot>,
    pub current_rank: Option<u64>,
    pub events: Vec<DriverQueueHistoryEvent>,
}

/// A single driver entry in the queue
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct QueueDriverEntry {
    pub driver_id: DriverId,
    pub queue_position: u64, // 1-indexed
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_entry_time: Option<DateTime<Utc>>,
}

/// Response for GET /internal/special-locations/{special_location_id}/queue/{vehicle_type}/drivers
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct QueueDriversResponse {
    pub drivers: Vec<QueueDriverEntry>,
    pub queue_size: u64,
}
