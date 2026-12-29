/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/
use crate::common::types::*;
use crate::domain::types::ui::location::PersonType;
use crate::environment::DriverOnlineTimeConfig;
use crate::outbound::types::LocationUpdate;
use crate::redis::keys::*;
use crate::tools::error::AppError;
use chrono::{DateTime, NaiveDateTime, Utc};
use fred::prelude::{KeysInterface, ListInterface, LuaInterface, SortedSetsInterface};
use fred::types::{Expiration, GeoPosition, GeoUnit, RedisValue, SetOptions, SortOrder};
use futures::Future;
use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};
use shared::redis::types::RedisConnectionPool;
use std::collections::HashMap;
use tracing::{error, info, warn};

const LONG_TRIP_BUFFER_SECS: i64 = 2 * 24 * 60 * 60;

/// Seconds a ride's keys should live: until 2 days after its expected end, never less than `redis_expiry`.
pub fn ride_key_ttl(now_ts: i64, expected_end_ts: Option<i64>, redis_expiry: u32) -> u32 {
    expected_end_ts
        .map(|end_ts| {
            end_ts
                .saturating_add(LONG_TRIP_BUFFER_SECS)
                .saturating_sub(now_ts)
        })
        .and_then(|ttl| u32::try_from(ttl).ok())
        .map_or(redis_expiry, |ttl| ttl.max(redis_expiry))
}

/// Sets the ride details (i.e, rideId and rideStatus) to the Redis store.
///
/// This function serializes the ride details into a JSON string and stores it
/// in the Redis store using the given key.
///
/// # Arguments
/// * `redis` - A connection pool to the Redis store.
/// * `redis_expiry` - The expiration time for the Redis key.
/// * `merchant_id` - The ID of the merchant.
/// * `driver_id` - The ID of the driver.
/// * `ride_id` - The ID of the ride.
/// * `ride_status` - The current status of the ride.
/// * `ride_info` - Ride related details based on vehicle category.
/// * `expected_end_ts` - Expected end of the ride in epoch seconds, if the backend sent one.
///
/// # Returns
/// * A Result indicating the success or failure of the operation.
#[allow(clippy::too_many_arguments)]
pub async fn set_ride_details_for_driver(
    redis: &RedisConnectionPool,
    redis_expiry: &u32,
    merchant_id: &MerchantId,
    driver_id: &DriverId,
    ride_id: RideId,
    ride_status: RideStatus,
    ride_info: Option<RideInfo>,
    expected_end_ts: Option<i64>,
) -> Result<(), AppError> {
    let ride_details = RideDetails {
        ride_id,
        ride_status,
        ride_info: ride_info.clone(),
        expected_end_ts,
    };
    redis
        .set_key(
            &on_ride_details_key(merchant_id, driver_id),
            ride_details,
            *redis_expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    // For bus rides with external GPS, cache reverse mapping: plate_number -> driver_info
    if let Some(RideInfo::Bus {
        bus_number,
        group_id,
        ..
    }) = ride_info
    {
        let driver_info = DriverByPlateResp {
            driver_id: driver_id.inner(),
            merchant_id: merchant_id.inner(),
            bus_number: Some(bus_number.clone()),
            group_id: group_id.clone(),
            vehicle_service_tier_type: VehicleType::BusNonAc, // Default - GPS provider should send actual type
        };

        redis
            .set_key(
                &driver_info_by_plate_key(&bus_number),
                driver_info,
                *redis_expiry,
            )
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
    }

    Ok(())
}

/// Fetches the details of a specific ride from the Redis database.
///
/// This function looks up the ride details for a given merchant and driver
/// in the persistent Redis database. If the ride details exist, they are
/// deserialized from a JSON string into a `RideDetails` object.
///
/// # Arguments
///
/// * `redis` - A reference to the Redis connection pool.
/// * `driver_id` - A reference to the ID of the driver.
/// * `merchant_id` - A reference to the ID of the merchant.
///
/// # Returns
///
/// A `Result` which is:
///
/// * `Ok(Some(RideDetails))` if the ride details are found and successfully deserialized.
/// * `Ok(None)` if the ride details are not found.
/// * `Err(AppError::DeserializationError)` if there's an error during deserialization.
pub async fn get_ride_details(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
) -> Result<Option<RideDetails>, AppError> {
    redis
        .get_key::<RideDetails>(&on_ride_details_key(merchant_id, driver_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn get_all_driver_ride_details(
    redis: &RedisConnectionPool,
    driver_ids: &[DriverId],
    merchant_id: &MerchantId,
) -> Result<Vec<Option<RideDetails>>, AppError> {
    let driver_ride_details_keys = driver_ids
        .iter()
        .map(|driver_id| on_ride_details_key(merchant_id, driver_id))
        .collect::<Vec<String>>();

    redis
        .mget_keys::<RideDetails>(driver_ride_details_keys)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Cleans up the ride details for a given merchant, driver, and ride from the Redis store.
///
/// This function deletes several keys associated with the ride from the Redis store, including:
/// * Ride details specific to the merchant and driver.
/// * Driver details specific to the ride.
/// * Location details specific to the merchant and driver.
///
/// The driver's keys are kept if they belong to another ride, e.g. when an upcoming booking is
/// cancelled during a ride.
///
/// It is typically invoked after the completion or cancellation of a ride to remove any
/// temporary data associated with that ride.
///
/// # Arguments
/// * `redis` - A reference to the connection pool for the Redis store.
/// * `merchant_id` - A reference to the ID of the merchant.
/// * `driver_id` - A reference to the ID of the driver.
/// * `ride_id` - A reference to the ID of the ride.
///
/// # Returns
/// * `Ok(true)` if the driver's ride keys were cleaned up (this ride owned them or no active ride
///   was stored).
/// * `Ok(false)` if the driver is on another ride and its keys were kept.
/// * An `AppError` indicating the error that occurred.
///
/// # Errors
/// This function will return an `AppError` if there's a failure in deleting the keys
/// from the Redis store.
pub async fn ride_cleanup(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    driver_id: &DriverId,
    ride_id: &RideId,
    ride_info: &Option<RideInfo>,
) -> Result<bool, AppError> {
    let driver_is_on_another_ride = match get_ride_details(redis, driver_id, merchant_id).await {
        Ok(ride_details) => ride_details.is_some_and(|details| details.ride_id != *ride_id),
        Err(err) => {
            warn!("Could not read ride details before cleanup: {:?}", err);
            false
        }
    };

    if driver_is_on_another_ride {
        redis
            .delete_key(&on_ride_driver_details_key(ride_id))
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
    } else {
        redis
            .delete_keys(vec![
                &on_ride_details_key(merchant_id, driver_id),
                &on_ride_driver_details_key(ride_id),
                &on_ride_loc_key(merchant_id, driver_id),
                &on_pickup_loc_key(merchant_id, driver_id),
            ])
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
    }

    if let Some(RideInfo::Bus {
        route_code,
        bus_number,
        ..
    }) = ride_info
    {
        redis
            .hdel(&driver_loc_based_on_route_key(route_code), bus_number)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;

        // Clean up driver info cache (plate number mapping)
        redis
            .delete_key(&driver_info_by_plate_key(bus_number))
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
    }

    Ok(!driver_is_on_another_ride)
}

/// Stores the driver details associated with a specific ride into the Redis database.
///
/// This function serializes the `DriverDetails` object into a JSON string and stores it
/// in the persistent Redis database using a key generated from the provided `ride_id`.
/// The stored details also have an associated expiry time.
///
/// # Arguments
///
/// * `redis` - A reference to the Redis connection pool.
/// * `redis_expiry` - A reference to the expiration time (in seconds) for the stored data.
/// * `ride_id` - A reference to the ID of the ride for which driver details are being stored.
/// * `driver_details` - The details of the driver to be stored (driverId).
///
/// # Returns
///
/// A `Result` which is:
///
/// * `Ok(())` if the driver details are successfully stored.
/// * `Err(AppError::SerializationError)` if there's an error during serialization.
pub async fn set_on_ride_driver_details(
    redis: &RedisConnectionPool,
    redis_expiry: &u32,
    ride_id: &RideId,
    driver_details: DriverDetails,
) -> Result<(), AppError> {
    redis
        .set_key(
            &on_ride_driver_details_key(ride_id),
            driver_details,
            *redis_expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Retrieves driver details (driverId) associated with a specific ride.
///
/// This function queries a Redis datastore using the ride's ID as the key.
/// It then deserializes the JSON string from Redis into a `DriverDetails` struct.
///
/// # Parameters
/// - `redis`: A connection pool to the Redis datastore.
/// - `ride_id`: The ID of the ride whose driver details we want to fetch.
///
/// # Returns
/// - `Ok(Some(DriverDetails))` if the details are found and successfully deserialized.
/// - `Ok(None)` if no details are found for the given ride ID.
/// - `Err(AppError)` if there's an issue during the fetch or deserialization process.
pub async fn get_driver_details(
    redis: &RedisConnectionPool,
    ride_id: &RideId,
) -> Result<Option<DriverDetails>, AppError> {
    redis
        .get_key::<DriverDetails>(&on_ride_driver_details_key(ride_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

#[allow(clippy::too_many_arguments)]
pub async fn get_drivers_within_radius(
    redis: &RedisConnectionPool,
    nearby_bucket_threshold: &u64,
    merchant_id: &MerchantId,
    city: &CityName,
    vehicle: &VehicleType,
    bucket: &u64,
    location: Point,
    Radius(radius): &Radius,
) -> Result<Vec<DriverLocationPoint>, AppError> {
    let Latitude(lat) = location.lat;
    let Longitude(lon) = location.lon;

    let bucket_keys: Vec<String> = (0..*nearby_bucket_threshold)
        .map(|bucket_idx| driver_loc_bucket_key(merchant_id, city, vehicle, &(bucket - bucket_idx)))
        .collect();

    let nearby_drivers: Vec<(DriverId, Point)> = redis
        .mgeo_search(
            bucket_keys,
            GeoPosition::from((lon, lat)),
            (*radius, GeoUnit::Meters),
            SortOrder::Asc,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .into_iter()
        .map(|(driver_id, point)| {
            (
                DriverId(driver_id),
                Point {
                    lat: Latitude(point.lat),
                    lon: Longitude(point.lon),
                },
            )
        })
        .collect();

    info!("Get Nearby Drivers {:?}", nearby_drivers);

    let mut driver_ids: FxHashSet<DriverId> = FxHashSet::default();
    let mut resp: Vec<DriverLocationPoint> = Vec::with_capacity(nearby_drivers.len());

    for (driver_id, location) in nearby_drivers.into_iter() {
        if !(driver_ids.contains(&driver_id)) {
            driver_ids.insert(driver_id.to_owned());
            resp.push(DriverLocationPoint {
                driver_id,
                location,
            })
        }
    }

    Ok(resp)
}

/// Same as `get_drivers_within_radius`, but searches the dedicated per-tag GEO
/// buckets (see `driver_loc_tag_bucket_key`) instead of the per-vehicle-type ones.
/// Only drivers currently matched against the tag (see `get_matched_cohort_tags`,
/// derived from `driver-pool-data`) are ever written into these buckets by the
/// drainer, so no separate membership filter is needed on write -- but a
/// bucket entry can go stale (offline/on-ride/tier deselected since the last
/// ping), so candidates are re-verified live via `filter_active_cohort_drivers`.
#[allow(clippy::too_many_arguments)]
pub async fn get_drivers_within_tag_radius(
    redis: &RedisConnectionPool,
    secondary_redis: Option<&RedisConnectionPool>,
    nearby_bucket_threshold: &u64,
    merchant_id: &MerchantId,
    city: &CityName,
    tag: &str,
    bucket: &u64,
    location: Point,
    Radius(radius): &Radius,
) -> Result<Vec<DriverLocationPoint>, AppError> {
    let Latitude(lat) = location.lat;
    let Longitude(lon) = location.lon;

    let bucket_keys: Vec<String> = (0..*nearby_bucket_threshold)
        .map(|bucket_idx| driver_loc_tag_bucket_key(merchant_id, city, tag, &(bucket - bucket_idx)))
        .collect();

    let nearby_drivers: Vec<(DriverId, Point)> = redis
        .mgeo_search(
            bucket_keys,
            GeoPosition::from((lon, lat)),
            (*radius, GeoUnit::Meters),
            SortOrder::Asc,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .into_iter()
        .map(|(driver_id, point)| {
            (
                DriverId(driver_id),
                Point {
                    lat: Latitude(point.lat),
                    lon: Longitude(point.lon),
                },
            )
        })
        .collect();

    info!("Get Nearby Drivers By Tag {:?}", nearby_drivers);

    let mut driver_ids: FxHashSet<DriverId> = FxHashSet::default();
    let mut deduped: Vec<DriverLocationPoint> = Vec::with_capacity(nearby_drivers.len());

    for (driver_id, location) in nearby_drivers.into_iter() {
        if !(driver_ids.contains(&driver_id)) {
            driver_ids.insert(driver_id.to_owned());
            deduped.push(DriverLocationPoint {
                driver_id,
                location,
            })
        }
    }

    if deduped.is_empty() {
        return Ok(deduped);
    }

    let candidate_ids: Vec<DriverId> = deduped.iter().map(|d| d.driver_id.clone()).collect();
    let still_active: FxHashSet<DriverId> =
        filter_active_cohort_drivers(redis, secondary_redis, tag, &candidate_ids)
            .await?
            .into_iter()
            .collect();

    let resp: Vec<DriverLocationPoint> = deduped
        .into_iter()
        .filter(|d| still_active.contains(&d.driver_id))
        .collect();

    Ok(resp)
}

/// Partial view of the JSON the driver-app backend writes to
/// `driver-pool-data:{driverId}` (`SharedLogic/DriverPool/DriverPoolData.hs`,
/// ~45 fields total). Models the fields cohort-tag eligibility (`driver_tag`,
/// `selected_service_tiers`) and the live re-check (`active`/`mode`/`on_ride`,
/// see `filter_active_cohort_drivers`) need; every other field is silently
/// ignored by serde's default behavior (no `deny_unknown_fields` here).
/// Field names match Haskell's record fields verbatim, hence
/// `rename_all = "camelCase"` rather than any renaming.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverPoolDataForCohort {
    #[serde(default)]
    pub driver_tag: Option<Vec<String>>,
    #[serde(default)]
    pub selected_service_tiers: Option<Vec<String>>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub mode: Option<DriverMode>,
    #[serde(default)]
    pub on_ride: Option<bool>,
}

/// Fetches the cohort-relevant subset of a driver's `driver-pool-data` entry,
/// falling back to the secondary LTS Redis if the primary has no entry yet --
/// mirrors the driver-app backend's own `withLTSRedis`/`withSecondaryLTSRedis`
/// fallback for this same key, and this codebase's existing fallback pattern
/// (see `track_driver_location`'s use of `get_driver_details`/`get_driver_location`).
/// Returns `Ok(None)` if the key doesn't exist in either -- not an error: the
/// driver-app backend's own sync (`syncDriverPoolDataToLTS`) only merges into an
/// *existing* entry, so a driver who has never yet been part of a real pool
/// computation (`getOrBuildDriverPoolDataBatch`) simply has no entry yet. This
/// self-corrects on that driver's first real pool-computation cycle.
pub async fn get_driver_pool_data(
    redis: &RedisConnectionPool,
    secondary_redis: Option<&RedisConnectionPool>,
    driver_id: &DriverId,
) -> Result<Option<DriverPoolDataForCohort>, AppError> {
    let primary = redis
        .get_key::<DriverPoolDataForCohort>(&driver_pool_data_key(driver_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    match primary {
        Some(data) => Ok(Some(data)),
        None => match secondary_redis {
            Some(sr) => sr
                .get_key::<DriverPoolDataForCohort>(&driver_pool_data_key(driver_id))
                .await
                .map_err(|err| AppError::InternalError(err.to_string())),
            None => Ok(None),
        },
    }
}

/// Re-verifies a cohort-tag bucket's candidates against their *current*
/// `active`/`mode`/`on_ride` state and tier selection, closing the gap a
/// stale bucket entry can't: a driver who went offline, started a ride, or
/// deselected the tag's service tier since their last drained ping. Doesn't
/// catch a silently-disconnected driver (app killed, no signal) -- those
/// fields only change on an explicit write.
///
/// One `MGET` for all candidates, falling back to the secondary LTS Redis
/// only for misses (mirrors `get_driver_pool_data`'s per-driver fallback).
pub async fn filter_active_cohort_drivers(
    redis: &RedisConnectionPool,
    secondary_redis: Option<&RedisConnectionPool>,
    tag: &str,
    driver_ids: &[DriverId],
) -> Result<Vec<DriverId>, AppError> {
    if driver_ids.is_empty() {
        return Ok(vec![]);
    }

    let keys: Vec<String> = driver_ids.iter().map(driver_pool_data_key).collect();

    let mut resolved: Vec<Option<DriverPoolDataForCohort>> = redis
        .mget_keys(keys.clone())
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    if let Some(sr) = secondary_redis {
        let missing: Vec<(usize, String)> = resolved
            .iter()
            .enumerate()
            .filter(|(_, v)| v.is_none())
            .map(|(i, _)| (i, keys[i].clone()))
            .collect();

        if !missing.is_empty() {
            let (idxs, sec_keys): (Vec<usize>, Vec<String>) = missing.into_iter().unzip();
            let secondary: Vec<Option<DriverPoolDataForCohort>> = sr
                .mget_keys(sec_keys)
                .await
                .map_err(|err| AppError::InternalError(err.to_string()))?;
            for (idx, val) in idxs.into_iter().zip(secondary) {
                resolved[idx] = val;
            }
        }
    }

    Ok(driver_ids
        .iter()
        .zip(resolved)
        .filter(|(_, data)| {
            matches!(
                data,
                Some(d) if d.active == Some(true)
                    && d.mode == Some(DriverMode::ONLINE)
                    && d.on_ride != Some(true)
                    && d.selected_service_tiers.as_deref().unwrap_or(&[]).iter().any(|t| t == tag)
            )
        })
        .map(|(id, _)| id.clone())
        .collect())
}

/// Parses one raw `driverTag` entry as a cohort tag, returning every tier it
/// names. A `Cohort#<tier>[#expiry]` entry yields one tier; the multi-value
/// `Cohort#<tierA>&<tierB>[#expiry]` encoding yields both. `<tier>` is always the
/// same string as the gated `ServiceTierType` itself (e.g. "MAHILA_SHAKTI") -- no
/// separate short-code convention, so no mapping lookup is ever needed. No
/// whitelist -- any tier name is recognized without a corresponding Rust source
/// change, replicating `Lib/Yudhishthira/Tools/Utils.hs`'s `elemTagValue` +
/// `filterExpiredTags'` semantics exactly (verified directly against that
/// source): the value between the 1st and 2nd `#` is split on `&`, and an expiry
/// segment applies to the whole entry, so an expired tag yields nothing.
/// Returns `[]` for a non-`Cohort` entry or a malformed one.
///
/// Deliberately uses `split` (unbounded), not `splitn` -- Haskell's `T.splitOn`
/// splits on every `#` and only inspects the first three segments, silently
/// dropping anything beyond; a capped `splitn(3, ..)` would instead fold a 4th
/// segment into the 3rd, corrupting the expiry-timestamp parse.
fn parse_cohort_tiers(raw: &str, now: DateTime<Utc>) -> Vec<String> {
    let segments: Vec<&str> = raw.split('#').collect();
    if segments.first().copied() != Some("Cohort") {
        return Vec::new();
    }
    let Some(&values) = segments.get(1) else {
        return Vec::new();
    };
    let unexpired = match segments.get(2) {
        None => true, // no expiry segment: never expires
        Some(expiry_str) => match NaiveDateTime::parse_from_str(expiry_str, "%Y-%m-%dT%H:%M:%S") {
            Ok(naive) => DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc) >= now,
            Err(_) => true, // unparsable expiry: fail open, matches Haskell's `Nothing -> True`
        },
    };
    if !unexpired {
        return Vec::new();
    }
    values.split('&').map(|tier| tier.to_string()).collect()
}

/// Checks membership across every tier named by a cohort tag in one driver's
/// `driver-pool-data`, generically -- no whitelist, any `Cohort#X` (or
/// `Cohort#X&Y`) tag is recognized without a corresponding Rust source change.
/// For each such tier, verifies the driver's `selectedServiceTiers` includes it
/// before counting it as matched -- since the tag value and the tier name are
/// always the same string by convention, this is a pure in-memory check against
/// data already fetched in `pool_data`, with no further Redis I/O.
/// Called once per location ping on the ingestion hot path; returns only the
/// tags actually matched so the drainer only ever writes buckets a driver is
/// really eligible for. Returns `Ok(vec![])`, not an error, if the driver has no
/// `driver-pool-data` entry yet (see `get_driver_pool_data`'s bootstrap-gap note).
pub async fn get_matched_cohort_tags(
    redis: &RedisConnectionPool,
    secondary_redis: Option<&RedisConnectionPool>,
    driver_id: &DriverId,
) -> Result<Vec<String>, AppError> {
    let Some(pool_data) = get_driver_pool_data(redis, secondary_redis, driver_id).await? else {
        return Ok(Vec::new());
    };
    let driver_tag = pool_data.driver_tag.unwrap_or_default();
    let selected_service_tiers = pool_data.selected_service_tiers.unwrap_or_default();
    let now = Utc::now();

    let matched: Vec<String> = driver_tag
        .iter()
        .flat_map(|raw| parse_cohort_tiers(raw, now))
        .filter(|tier| selected_service_tiers.contains(tier))
        .collect();
    Ok(matched)
}

/// Fetches the last known location of a driver.
///
/// Queries the Redis datastore using the driver's ID and retrieves their last known location.
/// If the driver's details aren't found or the location isn't available, returns `None`.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `driver_id` - Unique identifier of the driver whose location is being fetched.
///
/// # Returns
///
/// A `Result` wrapping the driver's last known location as `Option<DriverLastKnownLocation>`,
/// or an `AppError` in case of deserialization failure.
pub async fn get_driver_location(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
) -> Result<Option<DriverAllDetails>, AppError> {
    redis
        .get_key::<DriverAllDetails>(&driver_details_key(driver_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Updates and stores the last known location of a driver.
///
/// This function creates a record of the driver's last known location, serializes it,
/// and then stores the serialized data in a Redis datastore.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `last_location_timstamp_expiry` - Expiry duration (in seconds) for the last known location record in Redis.
/// * `driver_id` - Unique identifier of the driver whose location is being updated.
/// * `merchant_id` - Identifier for the merchant associated with the driver.
/// * `last_location_pt` - Geographical point representing the driver's last known location.
/// * `last_location_ts` - Timestamp of when the driver was last at the specified location.
///
/// # Returns
///
/// A `Result` wrapping the driver's updated last known location (`DriverLastKnownLocation`),
/// or an `AppError` in case of serialization failure.
#[allow(clippy::too_many_arguments)]
pub async fn set_driver_last_location_update(
    redis: &RedisConnectionPool,
    last_location_timstamp_expiry: &u32,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    last_location_pt: &Point,
    last_location_ts: &TimeStamp,
    blocked_till: &Option<TimeStamp>,
    stop_detection: Option<StopDetection>,
    ride_status: &Option<RideStatus>,
    ride_notification_status: &Option<RideNotificationStatus>,
    detection_state: &Option<ViolationDetectionStateMap>,
    anti_detection_state: &Option<ViolationDetectionStateMap>,
    violation_trigger_flag: &Option<ViolationDetectionTriggerMap>,
    driver_pickup_distance: &Option<Meters>,
    bear: &Option<Direction>,
    vehicle_type: &Option<VehicleType>,
    group_id: &Option<String>,
    group_id2: &Option<String>,
) -> Result<DriverLastKnownLocation, AppError> {
    let last_known_location = DriverLastKnownLocation {
        location: Point {
            lat: last_location_pt.lat,
            lon: last_location_pt.lon,
        },
        timestamp: *last_location_ts,
        merchant_id: merchant_id.to_owned(),
        bear: *bear,
        vehicle_type: *vehicle_type,
        group_id: group_id.clone(),
        group_id2: group_id2.clone(),
    };

    let value = DriverAllDetails {
        driver_last_known_location: last_known_location.to_owned(),
        blocked_till: blocked_till.to_owned(),
        stop_detection,
        ride_status: ride_status.to_owned(),
        ride_notification_status: *ride_notification_status,
        driver_pickup_distance: *driver_pickup_distance,
        detection_state: detection_state.to_owned(),
        violation_trigger_flag: violation_trigger_flag.clone(),
        anti_detection_state: anti_detection_state.clone(),
        group_id: group_id.clone(),
    };

    redis
        .set_key(
            &driver_details_key(driver_id),
            value,
            *last_location_timstamp_expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    Ok(last_known_location)
}

/// Deletes the driver's waiting on-ride locations. The list is per driver, not per ride.
pub async fn delete_on_ride_driver_locations(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
) -> Result<(), AppError> {
    redis
        .delete_key(&on_ride_loc_key(merchant_id, driver_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Pushes a list of geographical locations to the end of a Redis list for a specific driver on a ride.
///
/// This function serializes each geographical point, then appends them to the end of a Redis list.
/// The list represents the locations visited by a driver during an active ride.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `driver_id` - Unique identifier of the driver.
/// * `merchant_id` - Identifier for the merchant associated with the driver.
/// * `geo_entries` - A slice of geographical points representing the locations to be added.
/// * `rpush_expiry` - Expiry duration (in seconds) for the list in Redis.
///
/// # Returns
///
/// A `Result` wrapping the length of the Redis list after the push operation (`i64`),
/// or an `AppError` in case of failures.
pub async fn push_on_ride_driver_locations(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    geo_entries: Vec<LocationUpdate>,
    rpush_expiry: &u32,
) -> Result<i64, AppError> {
    redis
        .rpush_with_expiry(
            &on_ride_loc_key(merchant_id, driver_id),
            geo_entries,
            *rpush_expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Retrieves the count of geographical locations for a driver during an active ride from Redis.
///
/// This function fetches the length of the Redis list that stores the locations visited by
/// a driver during an active ride. This list contains serialized geographical points.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `driver_id` - Unique identifier of the driver.
/// * `merchant_id` - Identifier for the merchant associated with the driver.
///
/// # Returns
///
/// A `Result` wrapping the length of the Redis list representing the count of geographical locations (`i64`),
/// or an `AppError` in case of failures.
pub async fn get_on_ride_driver_locations_count(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
) -> Result<i64, AppError> {
    redis
        .llen(&on_ride_loc_key(merchant_id, driver_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Fetches the driver's geographical locations during an active ride from Redis, and deletes it.
///
/// Retrieves a specified number of geographical points, based on the length parameter,
/// that were stored in Redis for a driver during an active ride.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `driver_id` - Unique identifier of the driver.
/// * `merchant_id` - Identifier for the merchant associated with the driver.
/// * `len` - The number of points to retrieve.
///
/// # Returns
///
/// A `Result` wrapping a vector of geographical points (`Vec<Point>`), or an `AppError` in case of failures.
pub async fn get_on_ride_driver_locations_and_delete(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    len: i64,
) -> Result<Vec<LocationUpdate>, AppError> {
    redis
        .lpop::<LocationUpdate>(&on_ride_loc_key(merchant_id, driver_id), Some(len as usize))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Fetches the driver's geographical locations during an active ride from Redis.
///
/// Retrieves a specified number of geographical points, based on the length parameter,
/// that were stored in Redis for a driver during an active ride.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `driver_id` - Unique identifier of the driver.
/// * `merchant_id` - Identifier for the merchant associated with the driver.
/// * `len` - The number of points to retrieve.
///
/// # Returns
///
/// A `Result` wrapping a vector of geographical points (`Vec<Point>`), or an `AppError` in case of failures.
pub async fn get_on_ride_driver_locations(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    len: i64,
) -> Result<Vec<LocationUpdate>, AppError> {
    redis
        .lrange::<LocationUpdate>(&on_ride_loc_key(merchant_id, driver_id), 0, len)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Appends a batch of pickup-leg location points (ride status `NEW`) to the
/// driver's pickup list in Redis.
pub async fn push_on_pickup_driver_locations(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    geo_entries: Vec<LocationUpdate>,
    rpush_expiry: &u32,
) -> Result<i64, AppError> {
    redis
        .rpush_with_expiry(
            &on_pickup_loc_key(merchant_id, driver_id),
            geo_entries,
            *rpush_expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn get_on_pickup_driver_locations_count(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
) -> Result<i64, AppError> {
    redis
        .llen(&on_pickup_loc_key(merchant_id, driver_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Pops (and deletes) up to `len` buffered pickup-leg location points.
pub async fn get_on_pickup_driver_locations_and_delete(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    len: i64,
) -> Result<Vec<LocationUpdate>, AppError> {
    redis
        .lpop::<LocationUpdate>(
            &on_pickup_loc_key(merchant_id, driver_id),
            Some(len as usize),
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Reads (without deleting) up to `len` buffered pickup-leg location points.
pub async fn get_on_pickup_driver_locations(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    len: i64,
) -> Result<Vec<LocationUpdate>, AppError> {
    redis
        .lrange::<LocationUpdate>(&on_pickup_loc_key(merchant_id, driver_id), 0, len)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Caches a driver's unique identifier (driverId) with a given authentication token in Redis.
///
/// Stores the driver's identifier associated with an authentication token for a specified expiry period.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `auth_token_expiry` - Duration of time (in seconds) for which the driver ID should be associated with the token.
/// * `token` - The authentication token.
/// * `auth_data` - The authenticated driver, merchant, city, cloud and bus-crew badge.
///
/// # Returns
///
/// A `Result` indicating success or an `AppError` in case of failures.
pub async fn set_driver_id(
    redis: &RedisConnectionPool,
    auth_token_expiry: &u32,
    token: &Token,
    auth_data: AuthData,
) -> Result<(), AppError> {
    redis
        .set_key(&set_driver_id_key(token), auth_data, *auth_token_expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Retrieves a driver's unique identifier (driverId) associated with a given authentication token from Redis.
///
/// Fetches the driver's identifier that was previously stored in Redis in association with an authentication token.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `token` - The authentication token.
///
/// # Returns
///
/// A `Result` wrapping the driver's unique identifier or `None` if not found, or an `AppError` in case of failures.
pub async fn get_driver_id(
    redis: &RedisConnectionPool,
    token: &Token,
) -> Result<Option<AuthData>, AppError> {
    redis
        .get_key::<AuthData>(&set_driver_id_key(token))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

// --- Generic person/entity Redis commands (unified keys) ---

/// Gets person auth data by token.
pub async fn get_person_identifier(
    redis: &RedisConnectionPool,
    person_type: PersonType,
    token: &Token,
) -> Result<Option<PersonAuthData>, AppError> {
    redis
        .get_key::<PersonAuthData>(&identifier_key(person_type, token))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Sets person identifier (token → auth data).
pub async fn set_person_identifier(
    redis: &RedisConnectionPool,
    person_type: PersonType,
    token: &Token,
    auth_data: &PersonAuthData,
    expiry: &u32,
) -> Result<(), AppError> {
    redis
        .set_key(&identifier_key(person_type, token), auth_data, *expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Gets entity details map for a person.
pub async fn get_entity_details_for_person(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
) -> Result<Option<PersonEntityDetailsMap>, AppError> {
    redis
        .get_key::<PersonEntityDetailsMap>(&entity_details_key(merchant_id, person_type, person_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Sets entity details map for a person.
pub async fn set_entity_details_for_person(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    details: &PersonEntityDetailsMap,
    expiry: &u32,
) -> Result<(), AppError> {
    redis
        .set_key(
            &entity_details_key(merchant_id, person_type, person_id),
            details,
            *expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Adds (or replaces) a single entity entry in the person's entity details map.
/// Creates the map if it doesn't exist yet.
pub async fn add_entity_for_person(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    entity_type: &str,
    entry: EntityEntry,
    expiry: &u32,
) -> Result<(), AppError> {
    let mut map = get_entity_details_for_person(redis, merchant_id, person_type, person_id)
        .await?
        .unwrap_or_else(|| PersonEntityDetailsMap {
            entities: std::collections::HashMap::new(),
            merchant_id: merchant_id.clone(),
        });
    map.entities.insert(entity_type.to_string(), entry);
    set_entity_details_for_person(redis, merchant_id, person_type, person_id, &map, expiry).await
}

/// Removes a single entity type from the person's entity details map.
/// Deletes the Redis key if the map becomes empty.
pub async fn remove_entity_for_person(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    entity_type: &str,
) -> Result<(), AppError> {
    let mut map =
        match get_entity_details_for_person(redis, merchant_id, person_type, person_id).await? {
            Some(m) => m,
            None => return Ok(()),
        };
    map.entities.remove(entity_type);
    if map.entities.is_empty() {
        redis
            .delete_key(&entity_details_key(merchant_id, person_type, person_id))
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))
    } else {
        set_entity_details_for_person(
            redis,
            merchant_id,
            person_type,
            person_id,
            &map,
            &3600, // default expiry for partial cleanup
        )
        .await
    }
}

/// Gets person ID by entity (entity_type: "ride" | "sos", entity_id: id string).
pub async fn get_person_by_entity(
    redis: &RedisConnectionPool,
    entity_type: &str,
    entity_id: &str,
) -> Result<Option<String>, AppError> {
    redis
        .get_key::<String>(&person_detail_by_entity_key(entity_type, entity_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Sets person ↔ entity mapping (person_id string stored by entity).
pub async fn set_person_by_entity(
    redis: &RedisConnectionPool,
    entity_type: &str,
    entity_id: &str,
    person_id: &PersonId,
    expiry: &u32,
) -> Result<(), AppError> {
    redis
        .set_key(
            &person_detail_by_entity_key(entity_type, entity_id),
            person_id.inner().clone(),
            *expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Gets person detail (last location, etc.).
pub async fn get_person_detail(
    redis: &RedisConnectionPool,
    person_type: PersonType,
    person_id: &PersonId,
) -> Result<Option<PersonAllDetails>, AppError> {
    redis
        .get_key::<PersonAllDetails>(&person_detail_key(person_type, person_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Sets person detail (last known location).
pub async fn set_person_detail(
    redis: &RedisConnectionPool,
    person_type: PersonType,
    person_id: &PersonId,
    details: &PersonAllDetails,
    expiry: &u32,
) -> Result<(), AppError> {
    redis
        .set_key(&person_detail_key(person_type, person_id), details, *expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Pushes locations to entity location list (vector, same as driver on_ride).
pub async fn push_entity_locations(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    geo_entries: Vec<Point>,
    rpush_expiry: &u32,
) -> Result<i64, AppError> {
    redis
        .rpush_with_expiry(
            &entity_loc_key(merchant_id, person_type, person_id),
            geo_entries,
            *rpush_expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Gets entity location list length.
pub async fn get_entity_locations_count(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
) -> Result<i64, AppError> {
    redis
        .llen(&entity_loc_key(merchant_id, person_type, person_id))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Gets entity locations and optionally removes them (for entity end).
pub async fn get_entity_locations(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    len: i64,
) -> Result<Vec<Point>, AppError> {
    redis
        .lrange::<Point>(&entity_loc_key(merchant_id, person_type, person_id), 0, len)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Gets entity locations and deletes them (pop).
pub async fn get_entity_locations_and_delete(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    len: i64,
) -> Result<Vec<Point>, AppError> {
    redis
        .lpop::<Point>(
            &entity_loc_key(merchant_id, person_type, person_id),
            Some(len as usize),
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Deletes all generic entity keys for a person (entity_details, person_detail_by_entity, entity_loc, person_detail).
pub async fn entity_cleanup_generic(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    entity_type: &str,
    entity_id: &str,
) -> Result<(), AppError> {
    let keys = [
        entity_details_key(merchant_id, person_type, person_id),
        person_detail_by_entity_key(entity_type, entity_id),
        entity_loc_key(merchant_id, person_type, person_id),
        person_detail_key(person_type, person_id),
    ];
    redis
        .delete_keys(keys.iter().map(String::as_str).collect::<Vec<&str>>())
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Executes a callback function while maintaining a lock in Redis.
///
/// Ensures that a specific operation represented by the callback function can be performed atomically by acquiring
/// a lock in Redis. If the lock is successfully acquired, the callback function is executed; otherwise, an error is returned.
///
/// # Arguments
///
/// * `redis` - A connection pool to the Redis datastore.
/// * `key` - The key in Redis for which the lock needs to be acquired.
/// * `expiry` - Duration of time (in seconds) for which the lock should be held.
/// * `callback` - The callback function to execute once the lock is acquired.
/// * `args` - Arguments to be passed to the callback function.
///
/// # Returns
///
/// A `Result` indicating success or an `AppError` in case of failures, specifically if the lock limit is exceeded.
pub async fn with_lock_redis<F, Args, Fut, T>(
    redis: &RedisConnectionPool,
    key: String,
    expiry: i64,
    callback: F,
    args: Args,
) -> Result<T, AppError>
where
    F: Fn(Args) -> Fut,
    Args: Send + 'static,
    Fut: Future<Output = Result<T, AppError>>,
{
    with_lock_redis_after_set(redis, key, expiry, None, callback, args).await
}

/// A `SET key value EX expiry` to send in the same pipeline as a lock acquire.
/// `value` is already serialized (JSON), like `RedisConnectionPool::set_key` stores it.
pub struct PendingSet {
    pub key: String,
    pub value: String,
    pub expiry: i64,
}

/// Same as [`with_lock_redis`], but first writes `pending_set` (if any) in the
/// same pipeline as the lock acquire, so the write and the lock cost one round
/// trip. The write is sent before the lock and is applied whether or not the
/// lock is obtained, exactly as when it is issued as a separate command first.
pub async fn with_lock_redis_after_set<F, Args, Fut, T>(
    redis: &RedisConnectionPool,
    key: String,
    expiry: i64,
    pending_set: Option<PendingSet>,
    callback: F,
    args: Args,
) -> Result<T, AppError>
where
    F: Fn(Args) -> Fut,
    Args: Send + 'static,
    Fut: Future<Output = Result<T, AppError>>,
{
    // Acquire with a single atomic `SET key true NX EX expiry` (one command, one
    // round trip). This replaces the old TTL check + MSETNX/EXPIRE pipeline,
    // which cost three commands and two round trips per call, and whose EXPIRE
    // also ran when MSETNX failed, extending the TTL of a lock held by someone else.
    match try_acquire_lock(redis, &key, expiry, pending_set).await {
        Ok(true) => {
            info!("Got lock : {}", &key);
            let resp = callback(args).await;
            redis
                .delete_key(&key)
                .await
                .map_err(|err| AppError::InternalError(err.to_string()))?;
            info!("Released lock : {}", &key);
            resp
        }
        Ok(false) => Err(AppError::UnderProcessing(key)),
        Err(err) => {
            error!("[Error] try_acquire_lock : {:?}", err);
            let _ = redis
                .delete_key(&key)
                .await
                .map_err(|err| AppError::InternalError(err.to_string()));
            Err(err)
        }
    }
}

/// Atomically sets `key` with an expiry only if it does not already exist
/// (`SET key true NX EX expiry`). Returns `Ok(true)` when the lock was acquired,
/// `Ok(false)` when the key is already held.
///
/// When `pending_set` is given, it is sent first in the same pipeline; a failure
/// of that write is returned as an error.
async fn try_acquire_lock(
    redis: &RedisConnectionPool,
    key: &str,
    expiry: i64,
    pending_set: Option<PendingSet>,
) -> Result<bool, AppError> {
    let Some(pending_set) = pending_set else {
        let reply: RedisValue = redis
            .writer_pool
            .set(
                key,
                true,
                Some(Expiration::EX(expiry)),
                Some(SetOptions::NX),
                false,
            )
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
        return Ok(!reply.is_null());
    };

    let pipeline = redis.writer_pool.next().pipeline();
    let _ = pipeline
        .set::<RedisValue, _, _>(
            pending_set.key.as_str(),
            pending_set.value,
            Some(Expiration::EX(pending_set.expiry)),
            None,
            false,
        )
        .await;
    let _ = pipeline
        .set::<RedisValue, _, _>(
            key,
            true,
            Some(Expiration::EX(expiry)),
            Some(SetOptions::NX),
            false,
        )
        .await;
    let replies: Vec<RedisValue> = pipeline
        .all()
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    match replies.as_slice() {
        [set_reply, lock_reply] if !set_reply.is_null() => Ok(!lock_reply.is_null()),
        case => Err(AppError::InternalError(format!(
            "Unexpected replies for SET {} + lock {} : {:?}",
            pending_set.key, key, case
        ))),
    }
}

/// Per-ping state of a driver, read in one pipelined round trip.
pub struct DriverPingState {
    pub driver_details: Option<DriverAllDetails>,
    pub ride_details: Option<RideDetails>,
    /// `None` when no rate-limit key was given (nothing was read).
    pub rate_limit_hits: Option<Option<Vec<i64>>>,
}

/// Reads the driver's stored details, ride details and (when `rate_limit_key`
/// is given) the location-update rate limiter hits in one pipelined round trip
/// on the reader pool, instead of up to three sequential GETs.
pub async fn get_driver_ping_state(
    redis: &RedisConnectionPool,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    rate_limit_key: Option<&str>,
) -> Result<DriverPingState, AppError> {
    let pipeline = redis.reader_pool.next().pipeline();
    let _ = pipeline
        .get::<RedisValue, _>(driver_details_key(driver_id))
        .await;
    let _ = pipeline
        .get::<RedisValue, _>(on_ride_details_key(merchant_id, driver_id))
        .await;
    if let Some(rate_limit_key) = rate_limit_key {
        let _ = pipeline.get::<RedisValue, _>(rate_limit_key).await;
    }
    let replies: Vec<RedisValue> = pipeline
        .all()
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    let mut replies = replies.into_iter();
    let driver_details = decode_json_reply::<DriverAllDetails>(replies.next())?;
    let ride_details = decode_json_reply::<RideDetails>(replies.next())?;
    let rate_limit_hits = match rate_limit_key {
        Some(_) => Some(decode_json_reply::<Vec<i64>>(replies.next())?),
        None => None,
    };
    Ok(DriverPingState {
        driver_details,
        ride_details,
        rate_limit_hits,
    })
}

/// Mirrors `RedisConnectionPool::get_key`: a string reply is JSON-decoded, a
/// null (or missing) reply is `None`, anything else is an error.
fn decode_json_reply<T: serde::de::DeserializeOwned>(
    reply: Option<RedisValue>,
) -> Result<Option<T>, AppError> {
    match reply {
        Some(RedisValue::String(val)) => serde_json::from_str(&val)
            .map(Some)
            .map_err(|err| AppError::InternalError(err.to_string())),
        Some(RedisValue::Null) | None => Ok(None),
        Some(case) => Err(AppError::InternalError(format!(
            "Unexpected RedisValue encountered : {:?}",
            case
        ))),
    }
}

/// Retrieve the last known locations for a list of drivers.
///
/// This function takes a reference to a Redis connection pool and a slice of driver IDs,
/// and returns a vector of optional last known locations for each driver. If there's an
/// error in retrieving or deserializing the data for a driver, `None` is returned for that driver.
///
/// # Arguments
///
/// * `redis` - A reference to the Redis connection pool.
/// * `driver_ids` - A slice containing the IDs of the drivers whose locations are to be fetched.
///
/// # Returns
///
/// A `Result` which is:
///
/// * `Ok(Vec<Option<DriverLastKnownLocation>>)` - A vector of optional last known locations for each driver.
/// * `Err(AppError)` - An error indicating what went wrong.
///
/// # Errors
///
/// This function will return `AppError::DeserializationError` if there's an error deserializing the driver details from Redis.
///
pub async fn get_all_driver_last_locations(
    redis: &RedisConnectionPool,
    driver_ids: &[DriverId],
) -> Result<Vec<Option<DriverLastKnownLocation>>, AppError> {
    let driver_last_location_updates_keys = driver_ids
        .iter()
        .map(driver_details_key)
        .collect::<Vec<String>>();

    let driver_last_known_location = redis
        .mget_keys::<DriverAllDetails>(driver_last_location_updates_keys)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .into_iter()
        .map(|opt_detail| opt_detail.map(|detail| detail.driver_last_known_location))
        .collect::<Vec<Option<DriverLastKnownLocation>>>();

    Ok(driver_last_known_location)
}

/// Push the driver location data to a non-persistent Redis store with specified expiration.
///
/// This function takes a map of geo entries representing driver locations and stores them in
/// a non-persistent Redis using the provided bucket expiry time. If there's no specified expiry for
/// individual entries, the entire bucket will expire after the provided time.
///
/// # Arguments
///
/// * `geo_entries` - A reference to a `FxHashMap` where the key represents the driver's identifier, city, bucket timestamp and merchantId
///   and the value is a vector of `GeoValue` indicating their respective geographical coordinates.
///
/// * `bucket_expiry` - A reference to an `i64` representing the time (in seconds) after which the
///   entire bucket of geo entries will expire in Redis.
///
/// * `redis` - A reference to the non-persistent Redis connection pool.
///
/// # Returns
///
/// A `Result` which is:
///
/// * `Ok(())` - Indicating the operation was successful.
/// * `Err(AppError)` - An error indicating what went wrong during the operation.
///
pub async fn push_drainer_driver_location(
    geo_entries: &DriversLocationMap,
    bucket_expiry: &i64,
    redis: &RedisConnectionPool,
) -> Result<(), AppError> {
    redis
        .mgeo_add_with_expiry(geo_entries, None, false, *bucket_expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn remove_route_location(
    redis: &RedisConnectionPool,
    route_code: &str,
    vehicle_number: &str,
) -> Result<(), AppError> {
    redis
        .hdel(&driver_loc_based_on_route_key(route_code), vehicle_number)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

#[allow(clippy::too_many_arguments)]
pub async fn set_route_location(
    redis: &RedisConnectionPool,
    route_code: &str,
    vehicle_number: &String,
    location: &Point,
    speed: &Option<SpeedInMeterPerSecond>,
    timestamp: &TimeStamp,
    ride_status: Option<RideStatus>,
    upcoming_stops: Option<Vec<UpcomingStop>>,
) -> Result<(), AppError> {
    let vehicle_tracking_info = VehicleTrackingInfo {
        schedule_relationship: None,
        start_time: None,
        trip_id: None,
        latitude: location.lat,
        longitude: location.lon,
        speed: *speed,
        timestamp: Some(*timestamp),
        ride_status,
        upcoming_stops,
    };
    redis
        .set_hash_fields_with_hashmap_expiry(
            &driver_loc_based_on_route_key(route_code),
            vec![(vehicle_number.to_owned(), vehicle_tracking_info)],
            86400,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn get_route_location(
    redis: &RedisConnectionPool,
    route_code: &str,
) -> Result<HashMap<String, VehicleTrackingInfo>, AppError> {
    redis
        .get_all_hash_fields(&driver_loc_based_on_route_key(route_code))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn get_route_location_by_vehicle_number(
    redis: &RedisConnectionPool,
    route_code: &str,
    vehicle_number: &str,
) -> Result<Option<VehicleTrackingInfo>, AppError> {
    redis
        .get_hash_field(&driver_loc_based_on_route_key(route_code), vehicle_number)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn get_trip_location(
    redis: &RedisConnectionPool,
    trip_code: &str,
) -> Result<HashMap<String, VehicleTrackingInfo>, AppError> {
    redis
        .get_all_hash_fields(&driver_loc_based_on_trip_key(trip_code))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn cache_google_stop_duration(
    redis: &RedisConnectionPool,
    source_stop_code: String,
    destination_stop_code: String,
    duration: Seconds,
) -> Result<(), AppError> {
    let route_config_key = google_stop_duration_key(&source_stop_code, &destination_stop_code);
    redis
        .set_key_without_expiry(&route_config_key, duration)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn get_google_stop_duration(
    redis: &RedisConnectionPool,
    source_stop_code: String,
    destination_stop_code: String,
) -> Result<Option<Seconds>, AppError> {
    let route_config_key = google_stop_duration_key(&source_stop_code, &destination_stop_code);
    redis
        .get_key::<Seconds>(&route_config_key)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Add a driver to the special-location ZSET for the given bucket (when enable_special_location_bucketing).
/// Score = timestamp; member = driver_id (JSON string). Sets key expiry.
///
/// Plain ZADD (no NX): each `(special_location_id, bucket)` pair is its own
/// world and the score is never queried for ordering — only membership is
/// consumed by `get_drivers_in_special_location`. Overwriting the score on
/// repeat pings is harmless and keeps the implementation simple.
pub async fn add_driver_to_special_location_zset(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    bucket: u64,
    driver_id: &DriverId,
    timestamp: &TimeStamp,
    bucket_expiry: i64,
) -> Result<(), AppError> {
    let key = special_location_drivers_key(special_location_id, &bucket);
    let score = timestamp.inner().timestamp() as f64;
    let member =
        serde_json::to_string(&driver_id.0).map_err(|e| AppError::InternalError(e.to_string()))?;
    redis
        .zadd(
            &key,
            None,
            None,
            false,
            false,
            vec![(score, member.as_str())],
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    redis
        .set_expiry(&key, bucket_expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Get the earliest stored server timestamp for a driver in a queue.
/// Returns `None` if no timestamp is currently stored (first entry, or
/// the entry has expired since the last ping).
pub async fn get_driver_queue_last_ts(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
) -> Result<Option<f64>, AppError> {
    redis
        .get_key::<f64>(&driver_queue_last_ts_key(
            special_location_id,
            vehicle_type,
            driver_id,
        ))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Set / refresh the earliest stored server timestamp for a driver in a
/// queue. The TTL is refreshed on every write so that drivers who keep
/// pinging in-fence retain their entry; drivers who exit and don't return
/// within the TTL window get a fresh entry on next arrival.
pub async fn set_driver_queue_last_ts(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
    timestamp: f64,
    expiry: u32,
) -> Result<(), AppError> {
    redis
        .set_key(
            &driver_queue_last_ts_key(special_location_id, vehicle_type, driver_id),
            &timestamp,
            expiry,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Batch-fetch queue last-ts for a sparse list of triples — `None` slots are
/// skipped in the MGET and returned as `None`. Output length matches the input
/// so callers can zip it against an actions vector without reshaping.
pub async fn batch_get_driver_queue_last_ts(
    redis: &RedisConnectionPool,
    triples: &[Option<(&str, &str, &str)>],
) -> Result<Vec<Option<f64>>, AppError> {
    if triples.is_empty() {
        return Ok(vec![]);
    }
    let mut keys: Vec<String> = Vec::with_capacity(triples.len());
    let mut slots: Vec<usize> = Vec::with_capacity(triples.len());
    for (idx, t) in triples.iter().enumerate() {
        if let Some((sl, vt, drv)) = t {
            keys.push(driver_queue_last_ts_key(sl, vt, drv));
            slots.push(idx);
        }
    }
    if keys.is_empty() {
        return Ok(vec![None; triples.len()]);
    }
    let raw: Vec<Option<f64>> = redis
        .mget_keys::<f64>(keys)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    let mut out: Vec<Option<f64>> = vec![None; triples.len()];
    for (slot, val) in slots.into_iter().zip(raw.into_iter()) {
        out[slot] = val;
    }
    Ok(out)
}

/// Delete the queue last-ts key. Called when a driver is actually evicted
/// from a queue (after hysteresis) so the next entry restarts cleanly.
pub async fn delete_driver_queue_last_ts(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
) -> Result<(), AppError> {
    redis
        .delete_key(&driver_queue_last_ts_key(
            special_location_id,
            vehicle_type,
            driver_id,
        ))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Remove a driver from the queue ZSET, then re-add with the given score.
/// Used when an out-of-order earlier server-timestamp arrives for a driver
/// who already has an entry — we lower the score so rank reflects the
/// earliest-known arrival.
///
/// ZREM + ZADD + EXPIRE go through one pipeline on a single writer
/// connection so the operations stay tightly grouped; another pod's
/// ZADD NX with a later timestamp during this window would still be a
/// no-op since the member is briefly absent for at most the inter-command
/// gap.
pub async fn replace_driver_in_queue_zset(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
    score: f64,
    queue_expiry: i64,
) -> Result<(), AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let member =
        serde_json::to_string(driver_id).map_err(|e| AppError::InternalError(e.to_string()))?;

    let pipeline = redis.writer_pool.next().pipeline();
    let _ = pipeline.zrem::<RedisValue, _, _>(&key, &member).await;
    let _ = pipeline
        .zadd::<RedisValue, _, _>(&key, None, None, false, false, (score, member.as_str()))
        .await;
    let _ = pipeline.expire::<(), _>(&key, queue_expiry).await;
    let _: Vec<RedisValue> = pipeline
        .all()
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(())
}

// --- Queue operations (airport/special zone FIFO queue, per vehicle type) ---

/// Tracking value stored in the driver queue tracking key.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DriverQueueTracking {
    pub special_location_id: String,
    pub vehicle_type: String,
    /// Consecutive out-of-geofence pings observed for this driver. Used for
    /// exit hysteresis: we only actually remove the driver from the queue
    /// after this reaches a configured threshold, so a single noisy GPS ping
    /// cannot evict a queued driver (who would otherwise re-enter at the tail).
    #[serde(default)]
    pub consecutive_exit_pings: u32,
    /// Last 0-indexed rank that was appended to the rank-history hash for
    /// this driver. The drainer only writes a new `enter:<rank>` entry when
    /// the post-write ZRANK differs from this — stationary drivers whose
    /// rank doesn't change skip the HSET entirely.
    #[serde(default)]
    pub last_recorded_rank: Option<u64>,
}

fn parse_driver_queue_tracking(
    value: serde_json::Value,
) -> Result<DriverQueueTracking, serde_json::Error> {
    match value {
        serde_json::Value::String(encoded) => serde_json::from_str(&encoded),
        value => serde_json::from_value(value),
    }
}

/// TTL applied to the per-driver rank-history list on every event write.
/// 24h gives operators a full day to inspect rank churn while debugging,
/// at the cost of more per-key memory for large fleets.
pub const RANK_HISTORY_TTL_SECS: i64 = 24 * 60 * 60;

/// On-wire shape of a single rank-history list entry. Each LPUSH writes a
/// JSON-serialized instance; reads deserialize back. Field names are short
/// to keep the per-entry payload compact in Redis.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct RankHistoryEntry {
    ts: f64,
    event: String,
}

/// Build the JSON payload that goes into the rank-history list for one event.
/// Single source of truth for the entry schema — both the standalone helper
/// (`append_rank_history_event`) and the drainer's inline LPUSH writes route
/// through this. Serialization can't fail for this fixed shape, so this
/// returns `String` directly and panics only on a serde regression.
pub(crate) fn rank_history_payload(ts: f64, event: &str) -> String {
    // Safety: RankHistoryEntry is a flat struct of f64 + String — serialization is infallible.
    match serde_json::to_string(&RankHistoryEntry {
        ts,
        event: event.to_string(),
    }) {
        Ok(s) => s,
        Err(_) => String::from("{}"),
    }
}

/// Append one event (e.g. `enter:<rank>`, `exit:hysteresis`, `exit:switch`,
/// `exit:manual`, `exit:offline`) to the head of a driver's rank-history
/// list and refresh its TTL in the same round trip. LPUSH gives newest-first
/// reads natively, no sort step required. Standalone (non-pipelined); the
/// drainer's batched path inlines the same LPUSH+EXPIRE pair into its
/// existing pipeline so it shares one round trip with the surrounding
/// ZADD/SET writes.
pub async fn append_rank_history_event(
    redis: &RedisConnectionPool,
    merchant_id: &str,
    driver_id: &str,
    timestamp: f64,
    event: &str,
) -> Result<(), AppError> {
    let key = driver_queue_rank_history_key(merchant_id, driver_id);
    let payload = rank_history_payload(timestamp, event);
    let pipeline = redis.writer_pool.next().pipeline();
    let _ = pipeline.lpush::<RedisValue, _, _>(&key, payload).await;
    let _ = pipeline.expire::<(), _>(&key, RANK_HISTORY_TTL_SECS).await;
    pipeline
        .all::<Vec<RedisValue>>()
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(())
}

/// Read every event from a driver's rank-history list. Returns newest-first
/// (LPUSH head order) — no sort is applied. Entries that fail JSON
/// deserialization are dropped (defensive: shouldn't happen for any payload
/// produced by `append_rank_history_event`). Read from the writer pool to
/// avoid replica-lag windows where a just-written event is invisible.
pub async fn get_driver_queue_rank_history(
    redis: &RedisConnectionPool,
    merchant_id: &str,
    driver_id: &str,
) -> Result<Vec<(f64, String)>, AppError> {
    let key = driver_queue_rank_history_key(merchant_id, driver_id);
    let raw: Vec<String> = redis
        .writer_pool
        .next()
        .lrange(&key, 0, -1)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(raw
        .into_iter()
        .filter_map(|s| serde_json::from_str::<RankHistoryEntry>(&s).ok())
        .map(|e| (e.ts, e.event))
        .collect())
}

/// Add a driver to the queue ZSET using ZADD NX (only if not already present).
/// This preserves original entry timestamp/position on subsequent pings.
pub async fn add_driver_to_queue(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
    timestamp: f64,
    queue_expiry: i64,
) -> Result<(), AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let member =
        serde_json::to_string(driver_id).map_err(|e| AppError::InternalError(e.to_string()))?;
    redis
        .zadd(
            &key,
            Some(SetOptions::NX),
            None,
            false,
            false,
            vec![(timestamp, member.as_str())],
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    redis
        .set_expiry(&key, queue_expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Remove a driver from the queue ZSET.
pub async fn remove_driver_from_queue(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
) -> Result<(), AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let member =
        serde_json::to_string(driver_id).map_err(|e| AppError::InternalError(e.to_string()))?;
    let _: u64 = redis
        .writer_pool
        .zrem(&key, member)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(())
}

/// Get a driver's 0-based rank in the queue ZSET.
pub async fn get_driver_queue_position(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
) -> Result<Option<u64>, AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let member =
        serde_json::to_string(driver_id).map_err(|e| AppError::InternalError(e.to_string()))?;
    let rank: Option<u64> = redis
        .reader_pool
        .zrank(&key, member)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(rank)
}

/// Get the total size of a queue ZSET.
pub async fn get_queue_size(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
) -> Result<u64, AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    redis
        .zcard(&key)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Atomically fetch the driver's 0-based rank and the total queue size in a
/// single Redis pipeline on one primary (writer) connection.
///
/// Two guarantees this gives us:
/// 1. `ZRANK` and `ZCARD` execute on the same connection in one round trip, so
///    the returned `(rank, size)` pair is mutually consistent.
/// 2. We read from the primary (not a replica), so a driver who was just
///    `ZADD`-ed on the primary will not appear missing due to replica lag —
///    which would otherwise cause the queue-position API to return `null` for
///    a driver who is actually in the queue.
pub async fn get_driver_queue_position_and_size(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
) -> Result<(Option<u64>, u64), AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let member =
        serde_json::to_string(driver_id).map_err(|e| AppError::InternalError(e.to_string()))?;

    let client = redis.writer_pool.next();
    let pipeline = client.pipeline();
    let _: RedisValue = pipeline
        .zrank(&key, member.as_str())
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    let _: RedisValue = pipeline
        .zcard(&key)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    let results: Vec<RedisValue> = pipeline
        .all()
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;

    let rank = results.first().and_then(|v| v.as_u64());
    let size = results.get(1).and_then(|v| v.as_u64()).unwrap_or(0);
    Ok((rank, size))
}

/// Set the tracking key for which queue a driver is currently in.
/// No TTL — only deleted explicitly on queue exit so we never lose track of
/// which queue a driver is in if location updates pause.
pub async fn set_driver_queue_tracking(
    redis: &RedisConnectionPool,
    merchant_id: &str,
    driver_id: &str,
    tracking: &DriverQueueTracking,
) -> Result<(), AppError> {
    let key = driver_queue_tracking_key(merchant_id, driver_id);
    redis
        .set_key_without_expiry(&key, tracking)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Get the tracking info (special_location_id + vehicle_type) the driver is currently queued in.
pub async fn get_driver_queue_tracking(
    redis: &RedisConnectionPool,
    merchant_id: &str,
    driver_id: &str,
) -> Result<Option<DriverQueueTracking>, AppError> {
    let key = driver_queue_tracking_key(merchant_id, driver_id);
    redis
        .get_key::<serde_json::Value>(&key)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?
        .map(parse_driver_queue_tracking)
        .transpose()
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Delete the driver queue tracking key.
pub async fn delete_driver_queue_tracking(
    redis: &RedisConnectionPool,
    merchant_id: &str,
    driver_id: &str,
) -> Result<(), AppError> {
    let key = driver_queue_tracking_key(merchant_id, driver_id);
    redis
        .delete_key(&key)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Batch-fetch driver queue tracking for multiple (merchant_id, driver_id) pairs using MGET.
pub async fn batch_get_driver_queue_trackings(
    redis: &RedisConnectionPool,
    pairs: &[(&str, &str)],
) -> Result<Vec<Option<DriverQueueTracking>>, AppError> {
    if pairs.is_empty() {
        return Ok(vec![]);
    }
    let keys: Vec<String> = pairs
        .iter()
        .map(|(mid, did)| driver_queue_tracking_key(mid, did))
        .collect();
    let values = redis
        .mget_keys::<serde_json::Value>(keys)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(values
        .into_iter()
        .zip(pairs)
        .map(|(value, (merchant_id, driver_id))| {
            parse_driver_queue_tracking(value?)
                .map_err(|err| {
                    error!(
                        tag = "[Queue Tracking Parse]",
                        merchant_id = %merchant_id,
                        driver_id = %driver_id,
                        error = %err,
                    )
                })
                .ok()
        })
        .collect())
}

pub async fn batch_check_drivers_on_ride(
    redis: &RedisConnectionPool,
    pairs: &[(&str, &str)],
) -> Result<Vec<bool>, AppError> {
    if pairs.is_empty() {
        return Ok(vec![]);
    }
    let keys: Vec<String> = pairs
        .iter()
        .map(|(mid, did)| {
            on_ride_details_key(&MerchantId(mid.to_string()), &DriverId(did.to_string()))
        })
        .collect();
    let results = redis
        .mget_keys::<RideDetails>(keys)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(results.iter().map(|r| r.is_some()).collect())
}

/// Add a driver to the queue ZSET using ZADD (without NX — overwrites existing score).
/// Used for manual queue insertion at a specific position.
pub async fn add_driver_to_queue_force(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    driver_id: &str,
    score: f64,
    queue_expiry: i64,
) -> Result<(), AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let member =
        serde_json::to_string(driver_id).map_err(|e| AppError::InternalError(e.to_string()))?;
    redis
        .zadd(
            &key,
            None, // no NX/XX option — always set
            None,
            false,
            false,
            vec![(score, member.as_str())],
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    redis
        .set_expiry(&key, queue_expiry)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// Get (member, score) pairs for a rank range in the queue ZSET (ZRANGE WITHSCORES).
pub async fn get_queue_scores_at_range(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    vehicle_type: &str,
    start: i64,
    end: i64,
) -> Result<Vec<(String, f64)>, AppError> {
    let key = special_location_queue_key(special_location_id, vehicle_type);
    let results: Vec<(String, f64)> = redis
        .reader_pool
        .zrange(&key, start, end, None, false, None, true)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(results)
}

/// Get all driver IDs in a special location by querying recent buckets.
pub async fn get_drivers_in_special_location(
    redis: &RedisConnectionPool,
    special_location_id: &str,
    current_bucket: &u64,
    nearby_bucket_threshold: &u64,
) -> Result<Vec<DriverId>, AppError> {
    let mut driver_ids = FxHashSet::default();
    for idx in 0..*nearby_bucket_threshold {
        let bucket = current_bucket.saturating_sub(idx);
        let key = special_location_drivers_key(special_location_id, &bucket);
        let members: Vec<String> = redis
            .zrange(&key, 0, -1, None, false, None, false)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
        for s in members {
            if let Ok(id) = serde_json::from_str::<String>(&s) {
                driver_ids.insert(DriverId(id));
            }
        }
    }
    Ok(driver_ids.into_iter().collect())
}

pub async fn get_vehicle_trip_owner(
    redis: &RedisConnectionPool,
    gtfs_id: &str,
    vehicle_no: &str,
) -> Result<Option<CachedTripOwner>, AppError> {
    redis
        .get_key::<CachedTripOwner>(&vehicle_trip_owner_key(gtfs_id, vehicle_no))
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

pub async fn set_vehicle_trip_owner(
    redis: &RedisConnectionPool,
    gtfs_id: &str,
    vehicle_no: &str,
    owner: &CachedTripOwner,
    expiry_secs: u32,
) -> Result<(), AppError> {
    redis
        .set_key(
            &vehicle_trip_owner_key(gtfs_id, vehicle_no),
            owner,
            expiry_secs,
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

/// The driver-app backend's `driver-pool-data:{driverId}` entry, as far as a shared cab with
/// no run needs it (see `DriverPoolDataForCohort` for how that entry is read).
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DriverPoolDataForSharedCab {
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub on_ride: Option<bool>,
    #[serde(default)]
    pub selected_service_tiers: Option<Vec<String>>,
    #[serde(default)]
    pub registration_no: Option<String>,
}

/// Plate of a driver who is online in a shared cab and on no ride.
pub fn shared_cab_standby_plate(data: DriverPoolDataForSharedCab) -> Option<String> {
    let is_shared_cab = data
        .selected_service_tiers
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .any(|tier| tier == "SHARED_CAB");
    (data.active == Some(true) && data.on_ride != Some(true) && is_shared_cab)
        .then_some(data.registration_no)
        .flatten()
}

pub async fn get_shared_cab_standby_plate(
    redis: &RedisConnectionPool,
    secondary_redis: Option<&RedisConnectionPool>,
    driver_id: &DriverId,
) -> Result<Option<String>, AppError> {
    let key = driver_pool_data_key(driver_id);
    let mut data = redis
        .get_key::<DriverPoolDataForSharedCab>(&key)
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))?;
    if let (None, Some(secondary_redis)) = (&data, secondary_redis) {
        data = secondary_redis
            .get_key::<DriverPoolDataForSharedCab>(&key)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?;
    }
    Ok(data.and_then(shared_cab_standby_plate))
}

/// KEYS[1] = day hash. ARGV = ping_ts, is_online (1/0), max_ping_gap_secs, expiry_secs,
/// utc_offset_secs. A counted gap is also split at local hour boundaries into the `hours` field,
/// a JSON array of 24 seconds counts indexed by local hour.
/// Both pings of a counted gap are in the same day's key, so a gap never crosses midnight.
/// Returns the day's online seconds.
const RECORD_DRIVER_ONLINE_TIME_LUA: &str = r#"
local key = KEYS[1]
local ts = tonumber(ARGV[1])
local offset = tonumber(ARGV[5])
local last = tonumber(redis.call('HGET', key, 'last_updated_at'))
if last == nil or ts > last then
    if last ~= nil and ts - last <= tonumber(ARGV[3]) then
        redis.call('HINCRBY', key, 'online_secs', ts - last)
        local raw = redis.call('HGET', key, 'hours')
        local hours = raw and cjson.decode(raw) or {0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0}
        local from = last
        while from < ts do
            local local_hour = math.floor((from + offset) / 3600)
            local to = math.min(ts, (local_hour + 1) * 3600 - offset)
            local slot = local_hour % 24 + 1
            hours[slot] = hours[slot] + to - from
            from = to
        end
        redis.call('HSET', key, 'hours', cjson.encode(hours))
    end
    if ARGV[2] == '1' then
        redis.call('HSET', key, 'last_updated_at', ts)
    else
        redis.call('HDEL', key, 'last_updated_at')
    end
    redis.call('EXPIRE', key, tonumber(ARGV[4]))
end
return tonumber(redis.call('HGET', key, 'online_secs')) or 0
"#;

/// Adds the time since the driver's previous ONLINE ping to the day's online
/// seconds when the gap is at most `max_ping_gap_secs`; a longer gap means the
/// driver dropped off and is not counted. An OFFLINE ping counts the time up to
/// itself and closes the session, so the next ONLINE ping starts afresh.
/// Pings older than the last counted one are ignored. SILENT counts as online.
/// Counted time is also bucketed per local hour (the `hours` array) for hour-aligned time bounds.
pub async fn record_driver_online_time(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    driver_id: &DriverId,
    ping_ts: &TimeStamp,
    driver_mode: &DriverMode,
    config: &DriverOnlineTimeConfig,
) -> Result<i64, AppError> {
    let local_ts = ping_ts.inner() + chrono::Duration::minutes(i64::from(config.utc_offset_mins));
    let key = driver_online_time_key(merchant_id, driver_id, &local_ts.date_naive());
    let is_online = !matches!(driver_mode, DriverMode::OFFLINE);
    redis
        .writer_pool
        .eval(
            RECORD_DRIVER_ONLINE_TIME_LUA,
            key,
            vec![
                ping_ts.inner().timestamp(),
                i64::from(is_online),
                i64::from(config.max_ping_gap_secs),
                i64::from(config.expiry_secs),
                i64::from(config.utc_offset_mins) * 60,
            ],
        )
        .await
        .map_err(|err| AppError::InternalError(err.to_string()))
}

#[cfg(test)]
mod ride_key_ttl_tests {
    use super::*;

    const DAY: u32 = 86400;
    const NOW: i64 = 1_797_740_489; // 20 Dec, 09:51:29 IST

    #[test]
    fn a_ride_without_an_expected_end_keeps_the_default_expiry() {
        assert_eq!(ride_key_ttl(NOW, None, DAY), DAY);
    }

    #[test]
    fn a_long_trip_lives_until_two_days_after_its_expected_end() {
        let two_days_away = NOW + 2 * i64::from(DAY);
        assert_eq!(ride_key_ttl(NOW, Some(two_days_away), DAY), 4 * DAY);
    }

    #[test]
    fn a_54_hour_round_trip_with_a_26_hour_gps_gap_stays_linked() {
        let booked_return = NOW + 171_751; // 22 Dec, 09:34:00
        let ride_end = NOW + 194_799; // 22 Dec, 15:58:08
        let ttl = ride_key_ttl(NOW, Some(booked_return), DAY);
        assert!(NOW + i64::from(ttl) > ride_end);
    }

    #[test]
    fn a_late_edit_never_shortens_the_expiry_below_the_default() {
        for days_past_expected_end in [1, 2, 3, 30] {
            let expected_end = NOW - days_past_expected_end * i64::from(DAY);
            assert_eq!(ride_key_ttl(NOW, Some(expected_end), DAY), DAY);
        }
    }

    #[test]
    fn an_impossible_expected_end_falls_back_to_the_default() {
        assert_eq!(ride_key_ttl(NOW, Some(NOW * 1000), DAY), DAY);
        assert_eq!(ride_key_ttl(NOW, Some(i64::MAX), DAY), DAY);
        assert_eq!(ride_key_ttl(NOW, Some(i64::MIN), DAY), DAY);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod cohort_tag_tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn no_tiers() -> Vec<String> {
        Vec::new()
    }

    #[test]
    fn parses_bare_tag_with_no_expiry() {
        assert_eq!(
            parse_cohort_tiers("Cohort#MAHILA_SHAKTI", now()),
            vec!["MAHILA_SHAKTI".to_string()]
        );
    }

    #[test]
    fn recognizes_any_tier_no_whitelist() {
        // No prior knowledge of "AUTO_PLUS" required -- this is the whole point
        // of generalizing away from a hardcoded cohort list.
        assert_eq!(
            parse_cohort_tiers("Cohort#AUTO_PLUS", now()),
            vec!["AUTO_PLUS".to_string()]
        );
    }

    #[test]
    fn rejects_wrong_tag_name() {
        assert_eq!(parse_cohort_tiers("SafetyCohort#New", now()), no_tiers());
        assert_eq!(parse_cohort_tiers("TollCohort#None", now()), no_tiers());
    }

    #[test]
    fn splits_multi_value_tag_on_ampersand() {
        // The "Cohort#a&b" ArrayValue encoding: one driver in several cohorts at
        // once. Mirrors Haskell's `elemTagValue` splitting the value on `&`.
        assert_eq!(
            parse_cohort_tiers("Cohort#MAHILA_SHAKTI&AUTO_PLUS", now()),
            vec!["MAHILA_SHAKTI".to_string(), "AUTO_PLUS".to_string()]
        );
    }

    #[test]
    fn parses_unexpired_tag() {
        let future = "2099-01-01T00:00:00";
        let entry = format!("Cohort#MAHILA_SHAKTI#{future}");
        assert_eq!(
            parse_cohort_tiers(&entry, now()),
            vec!["MAHILA_SHAKTI".to_string()]
        );
    }

    #[test]
    fn parses_unexpired_multi_value_tag() {
        let future = "2099-01-01T00:00:00";
        let entry = format!("Cohort#MAHILA_SHAKTI&AUTO_PLUS#{future}");
        assert_eq!(
            parse_cohort_tiers(&entry, now()),
            vec!["MAHILA_SHAKTI".to_string(), "AUTO_PLUS".to_string()]
        );
    }

    #[test]
    fn rejects_expired_tag() {
        let past = "2000-01-01T00:00:00";
        let entry = format!("Cohort#MAHILA_SHAKTI#{past}");
        assert_eq!(parse_cohort_tiers(&entry, now()), no_tiers());
    }

    #[test]
    fn rejects_expired_multi_value_tag() {
        // The expiry segment applies to the whole entry: every value goes.
        let past = "2000-01-01T00:00:00";
        let entry = format!("Cohort#MAHILA_SHAKTI&AUTO_PLUS#{past}");
        assert_eq!(parse_cohort_tiers(&entry, now()), no_tiers());
    }

    #[test]
    fn malformed_expiry_fails_open() {
        // Matches Haskell's `filterExpiredTags'`: an unparsable expiry segment
        // is treated the same as no expiry at all (`Nothing -> True`), not a
        // rejection.
        let entry = "Cohort#MAHILA_SHAKTI#not-a-timestamp";
        assert_eq!(
            parse_cohort_tiers(entry, now()),
            vec!["MAHILA_SHAKTI".to_string()]
        );
    }

    #[test]
    fn extra_segments_beyond_expiry_are_ignored() {
        // Regression test for the `split` vs `splitn` gotcha: Haskell's
        // `T.splitOn` splits on every `#` and only inspects the first three
        // segments, silently dropping the rest. A capped `splitn(3, ..)`
        // would instead fold a 4th segment into the 3rd, corrupting the
        // expiry-timestamp parse.
        let future = "2099-01-01T00:00:00";
        let entry = format!("Cohort#MAHILA_SHAKTI#{future}#extra#segments");
        assert_eq!(
            parse_cohort_tiers(&entry, now()),
            vec!["MAHILA_SHAKTI".to_string()]
        );
    }

    #[test]
    fn extracts_tiers_from_multiple_entries() {
        let tags = [
            "SafetyCohort#New".to_string(),
            "Cohort#MAHILA_SHAKTI".to_string(),
            "TollCohort#None".to_string(),
            "Cohort#AUTO_PLUS".to_string(),
        ];
        let now = now();
        let matched: Vec<String> = tags
            .iter()
            .flat_map(|raw| parse_cohort_tiers(raw, now))
            .collect();
        assert_eq!(
            matched,
            vec!["MAHILA_SHAKTI".to_string(), "AUTO_PLUS".to_string()]
        );
    }

    /// Mirrors `get_matched_cohort_tags`'s core filtering logic (parse tags,
    /// keep only those also present in `selectedServiceTiers`) without the
    /// surrounding Redis fetch -- this is now a pure computation over already
    /// -fetched data, so a driver holding a cohort tag for a tier they haven't
    /// (or no longer) selected must not be counted as matched, even though the
    /// tag itself is present and unexpired.
    #[test]
    fn only_matches_tags_present_in_selected_service_tiers() {
        let driver_tag = [
            "Cohort#MAHILA_SHAKTI".to_string(),
            "Cohort#AUTO_PLUS".to_string(),
        ];
        let selected_service_tiers = ["AUTO_RICKSHAW".to_string(), "MAHILA_SHAKTI".to_string()];
        let now = now();

        let matched: Vec<String> = driver_tag
            .iter()
            .flat_map(|raw| parse_cohort_tiers(raw, now))
            .filter(|tier| selected_service_tiers.contains(tier))
            .collect();

        // AUTO_PLUS is tagged but not selected -- correctly excluded.
        assert_eq!(matched, vec!["MAHILA_SHAKTI".to_string()]);
    }

    #[test]
    fn multi_value_tag_matched_per_value_against_selected_tiers() {
        // One "Cohort#a&b" entry, only one of whose values the driver has
        // selected -- only that value is counted as matched.
        let driver_tag = ["Cohort#MAHILA_SHAKTI&AUTO_PLUS".to_string()];
        let selected_service_tiers = ["AUTO_RICKSHAW".to_string(), "MAHILA_SHAKTI".to_string()];
        let now = now();

        let matched: Vec<String> = driver_tag
            .iter()
            .flat_map(|raw| parse_cohort_tiers(raw, now))
            .filter(|tier| selected_service_tiers.contains(tier))
            .collect();

        assert_eq!(matched, vec!["MAHILA_SHAKTI".to_string()]);
    }

    #[test]
    fn deserializes_driver_pool_data_ignoring_unknown_fields() {
        // Realistic ~45-field DriverPoolData payload (captured live from a dev
        // driver-pool-data:{driverId} entry) - only driverTag/selectedServiceTiers
        // should populate; everything else must be silently ignored, proving
        // this partial struct tolerates the full real-world shape.
        let json = r#"{"acRestrictionLiftCount":0,"acUsageRestrictionType":"NoRestriction","active":true,"airConditionScore":null,"airConditioned":false,"bankAccountPaymentMode":null,"blocked":false,"canSwitchToInterCity":true,"canSwitchToIntraCity":true,"canSwitchToRental":false,"chargesEnabled":false,"clientBundleVersion":null,"clientConfigVersion":null,"clientDevice":null,"clientSdkVersion":null,"cloudType":"AWS","deviceToken":"abc","driverId":"fac674ef-c064-4f88-b63d-f593d5c4338d","driverTag":["Cohort#MAHILA_SHAKTI","SafetyCohort#New"],"driverTripEndLocation":null,"enableForAirport":"ENABLED","enabled":true,"fleetOwnerId":null,"forwardBatchingEnabled":true,"gender":"UNKNOWN","goHomeStatus":null,"hasAdvanceBooking":false,"hasRideStarted":false,"isPetModeEnabled":false,"isSpecialLocWarrior":false,"language":"ENGLISH","latestScheduledBooking":null,"latestScheduledPickup":null,"luggageCapacity":null,"mYManufacturing":"2024-01-01","maxPickupRadius":null,"mode":"ONLINE","onRide":false,"onRideTripCategory":"OneWay_OneWayOnDemandDynamicOffer","registrationNo":"UP16MT6438","safetyPlusEnabled":false,"schemaVersion":4,"selectedServiceTiers":["AUTO_RICKSHAW","MAHILA_SHAKTI"],"softBlockStiers":null,"subscribed":true,"tollRouteBlockedTill":null,"totalRides":0,"tripDistanceMaxThreshold":null,"tripDistanceMinThreshold":null,"variant":"AUTO_RICKSHAW","vehicleRating":null,"vehicleTags":null}"#;

        let parsed: DriverPoolDataForCohort = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed.driver_tag,
            Some(vec![
                "Cohort#MAHILA_SHAKTI".to_string(),
                "SafetyCohort#New".to_string()
            ])
        );
        assert_eq!(
            parsed.selected_service_tiers,
            Some(vec![
                "AUTO_RICKSHAW".to_string(),
                "MAHILA_SHAKTI".to_string()
            ])
        );
        // active/mode/onRide parse too: bare `true`/`"ONLINE"`/`false`,
        // matching DriverMode's plain string encoding on the Haskell side.
        assert_eq!(parsed.active, Some(true));
        assert_eq!(parsed.mode, Some(DriverMode::ONLINE));
        assert_eq!(parsed.on_ride, Some(false));
    }

    #[test]
    fn deserializes_missing_fields_as_none() {
        let parsed: DriverPoolDataForCohort = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed.driver_tag, None);
        assert_eq!(parsed.selected_service_tiers, None);
        assert_eq!(parsed.active, None);
        assert_eq!(parsed.mode, None);
        assert_eq!(parsed.on_ride, None);
    }

    /// Mirrors filter_active_cohort_drivers's eligibility predicate as a pure
    /// function over already-fetched data.
    fn is_live_eligible(data: &DriverPoolDataForCohort, tag: &str) -> bool {
        data.active == Some(true)
            && data.mode == Some(DriverMode::ONLINE)
            && data.on_ride != Some(true)
            && data
                .selected_service_tiers
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .any(|t| t == tag)
    }

    #[test]
    fn online_and_not_on_ride_is_eligible() {
        let data = DriverPoolDataForCohort {
            driver_tag: None,
            selected_service_tiers: Some(vec!["MAHILA_SHAKTI".to_string()]),
            active: Some(true),
            mode: Some(DriverMode::ONLINE),
            on_ride: Some(false),
        };
        assert!(is_live_eligible(&data, "MAHILA_SHAKTI"));
    }

    #[test]
    fn explicitly_offline_is_excluded() {
        // Driver was ONLINE at ping time but has since toggled off.
        let data = DriverPoolDataForCohort {
            driver_tag: None,
            selected_service_tiers: Some(vec!["MAHILA_SHAKTI".to_string()]),
            active: Some(false),
            mode: Some(DriverMode::OFFLINE),
            on_ride: Some(false),
        };
        assert!(!is_live_eligible(&data, "MAHILA_SHAKTI"));
    }

    #[test]
    fn started_a_ride_since_last_ping_is_excluded() {
        let data = DriverPoolDataForCohort {
            driver_tag: None,
            selected_service_tiers: Some(vec!["MAHILA_SHAKTI".to_string()]),
            active: Some(true),
            mode: Some(DriverMode::ONLINE),
            on_ride: Some(true),
        };
        assert!(!is_live_eligible(&data, "MAHILA_SHAKTI"));
    }

    #[test]
    fn silent_mode_is_excluded() {
        // ONLINE specifically -- SILENT must not pass.
        let data = DriverPoolDataForCohort {
            driver_tag: None,
            selected_service_tiers: Some(vec!["MAHILA_SHAKTI".to_string()]),
            active: Some(true),
            mode: Some(DriverMode::SILENT),
            on_ride: Some(false),
        };
        assert!(!is_live_eligible(&data, "MAHILA_SHAKTI"));
    }

    #[test]
    fn no_driver_pool_data_entry_is_excluded() {
        // No pool-data entry at all -- fields all None, must not be eligible.
        let data = DriverPoolDataForCohort {
            driver_tag: None,
            selected_service_tiers: None,
            active: None,
            mode: None,
            on_ride: None,
        };
        assert!(!is_live_eligible(&data, "MAHILA_SHAKTI"));
    }

    #[test]
    fn tier_no_longer_selected_is_excluded() {
        // The gap this closes: driver was still eligible for the tier at
        // ping time (that's how they landed in the tag bucket), but has
        // since deselected it -- active/mode/onRide all still pass, only
        // the tier check should exclude them.
        let data = DriverPoolDataForCohort {
            driver_tag: None,
            selected_service_tiers: Some(vec!["COMFY".to_string()]),
            active: Some(true),
            mode: Some(DriverMode::ONLINE),
            on_ride: Some(false),
        };
        assert!(!is_live_eligible(&data, "MAHILA_SHAKTI"));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod driver_queue_tracking_tests {
    use super::*;

    fn tracking() -> DriverQueueTracking {
        DriverQueueTracking {
            special_location_id: "airport".to_string(),
            vehicle_type: "SEDAN".to_string(),
            consecutive_exit_pings: 1,
            last_recorded_rank: None,
        }
    }

    #[test]
    fn parses_tracking_stored_as_object() {
        let stored = serde_json::to_string(&tracking()).unwrap();
        let value = serde_json::from_str(&stored).unwrap();
        assert_eq!(parse_driver_queue_tracking(value).unwrap(), tracking());
    }

    #[test]
    fn parses_tracking_stored_as_encoded_string() {
        let encoded = serde_json::to_string(&tracking()).unwrap();
        let stored = serde_json::to_string(&encoded).unwrap();
        let value = serde_json::from_str(&stored).unwrap();
        assert_eq!(parse_driver_queue_tracking(value).unwrap(), tracking());
    }

    #[test]
    fn rejects_value_that_is_not_tracking() {
        assert!(parse_driver_queue_tracking(serde_json::json!("not tracking")).is_err());
        assert!(parse_driver_queue_tracking(serde_json::json!({"vehicle_type": "SEDAN"})).is_err());
    }
}
