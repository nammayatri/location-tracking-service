/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/
#![allow(clippy::all)]
use crate::common::detection::*;
use crate::common::stop_detection::*;
use crate::common::utils::is_within_polygon;
use crate::common::utils::{
    distance_between_in_meters, estimated_upcoming_stops_eta, get_base_vehicle_type, get_city,
    get_upcoming_stops_by_route_code,
};
use crate::common::{
    sliding_window_rate_limiter::{sliding_window_limiter, sliding_window_next_hits},
    types::*,
};
use crate::domain::types::ui::location::{
    DriverLocationResponse, PersonLocationResponse, PersonType, UpdateDriverLocationRequest,
    UpdatePersonLocationRequest,
};
use crate::environment::AppState;
use crate::kafka::producers::kafka_stream_updates;
use crate::outbound::external::driver_source_departed;
use crate::outbound::external::get_distance_matrix;
use crate::outbound::external::trigger_detection_alert;
use crate::outbound::external::{
    authenticate_bap, authenticate_dobpp, bulk_location_update_dobpp,
    bulk_location_update_pickup_dobpp, driver_reached_destination,
    forward_driver_location_to_cloud, resolve_vehicle_trip_owner, trigger_fcm_bap,
    trigger_fcm_dobpp, trigger_stop_detection_event,
};
use crate::outbound::types::{LocationUpdate, ViolationDetectionReq};
use crate::redis::{commands::*, keys::*};
use crate::tools::error::AppError;
use crate::tools::prometheus::{MEASURE_DURATION, QUEUE_EVICTIONS, VEHICLE_TRIP_OWNER_CHECKS};
use actix::Arbiter;
use actix_web::{web::Data, HttpResponse};
use chrono::Utc;
use futures::future::join_all;
use futures::Future;
use reqwest::Url;
use shared::measure_latency_duration;
use shared::redis::types::RedisConnectionPool;
use std::collections::HashMap;
use std::env::var;
use std::pin::Pin;
use std::time::Duration;
use strum::IntoEnumIterator;
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

#[macros::measure_duration]
async fn get_driver_id_from_authentication(
    redis: &RedisConnectionPool,
    auth_url: &Url,
    auth_api_key: &str,
    auth_token_expiry: &u32,
    token: &Token,
) -> Result<
    (
        DriverId,
        MerchantId,
        MerchantOperatingCityId,
        Option<CloudType>,
        Option<String>,
    ),
    AppError,
> {
    match get_driver_id(redis, token).await? {
        Some(auth_data) => Ok((
            auth_data.driver_id,
            auth_data.merchant_id,
            auth_data.merchant_operating_city_id,
            auth_data.cloud_type,
            auth_data.operator_badge_token,
        )),
        None => {
            let response = authenticate_dobpp(auth_url, token.0.as_str(), auth_api_key).await?;
            let auth_data = AuthData {
                driver_id: response.driver_id,
                merchant_id: response.merchant_id,
                merchant_operating_city_id: response.merchant_operating_city_id,
                cloud_type: response.cloud_type,
                operator_badge_token: response.operator_badge_token,
            };
            set_driver_id(redis, auth_token_expiry, token, auth_data.clone()).await?;
            Ok((
                auth_data.driver_id,
                auth_data.merchant_id,
                auth_data.merchant_operating_city_id,
                auth_data.cloud_type,
                auth_data.operator_badge_token,
            ))
        }
    }
}

#[macros::measure_duration]
async fn get_rider_id_from_authentication(
    redis: &RedisConnectionPool,
    auth_url: &Url,
    auth_api_key: &str,
    auth_token_expiry: &u32,
    token: &Token,
) -> Result<(PersonId, MerchantId, MerchantOperatingCityId), AppError> {
    if var("DEV").is_ok() {
        Ok((
            PersonId(token.to_owned().inner()),
            MerchantId("dev".to_string()),
            MerchantOperatingCityId("dev".to_string()),
        ))
    } else {
        match get_person_identifier(redis, PersonType::Rider, token).await? {
            Some(auth_data) => Ok((
                PersonId(auth_data.person_id),
                auth_data.merchant_id,
                auth_data.merchant_operating_city_id,
            )),
            None => {
                let response = authenticate_bap(auth_url, token.0.as_str(), auth_api_key).await?;
                let auth_data = PersonAuthData {
                    person_id: response.person_id.inner().to_string(),
                    merchant_id: response.merchant_id.to_owned(),
                    merchant_operating_city_id: response.merchant_operating_city_id.to_owned(),
                };
                set_person_identifier(
                    redis,
                    PersonType::Rider,
                    token,
                    &auth_data,
                    auth_token_expiry,
                )
                .await?;
                Ok((
                    response.person_id,
                    auth_data.merchant_id,
                    auth_data.merchant_operating_city_id,
                ))
            }
        }
    }
}

#[derive(serde::Serialize)]
struct BusGpsUpdate {
    #[serde(rename = "deviceId")]
    device_id: String,
    #[serde(rename = "vehicleNo")]
    vehicle_no: String,
    #[serde(rename = "personType")]
    person_type: &'static str,
    #[serde(rename = "gtfsId")]
    gtfs_id: String,
    #[serde(rename = "routeCode", skip_serializing_if = "Option::is_none")]
    route_code: Option<String>,
    #[serde(rename = "tripId", skip_serializing_if = "Option::is_none")]
    trip_id: Option<String>,
    #[serde(rename = "driverId", skip_serializing_if = "Option::is_none")]
    driver_id: Option<String>,
    lat: f64,
    #[serde(rename = "long")]
    lon: f64,
    timestamp: i64,
    #[serde(rename = "serverTime")]
    server_time: i64,
    provider: &'static str,
    /// Omitted, not defaulted to 0.0: 0 reads as "stopped" downstream.
    #[serde(skip_serializing_if = "Option::is_none")]
    speed: Option<SpeedInKiloMeterPerHour>,
}

/// Non-finite serializes as null, so filter — after converting, as scaling can overflow.
fn forwardable_speed_kmph(speed: Option<SpeedInMeterPerSecond>) -> Option<SpeedInKiloMeterPerHour> {
    speed
        .map(SpeedInKiloMeterPerHour::from)
        .filter(|kmph| kmph.inner().is_finite())
}

/// The trip and route a shared-cab ping may carry: its run's id and the route on the
/// ping, or, with no run, neither, and only for the plate the driver backend has
/// this driver online in. None refuses the ping.
fn shared_cab_trip_and_route(
    run_id: Option<String>,
    standby_plate: Option<&str>,
    vehicle_no: &str,
    route_code: Option<String>,
) -> Option<(Option<String>, Option<String>)> {
    match run_id {
        Some(run_id) => Some((Some(run_id), route_code)),
        None if standby_plate == Some(vehicle_no) => Some((None, None)),
        None => None,
    }
}

fn is_shared_cab_run(ride: &RideDetails) -> bool {
    matches!(ride.ride_info, Some(RideInfo::Bus { .. }))
}

fn check_owner(cached: &CachedTripOwner, badge: Option<&str>) -> OwnerCheck {
    let CachedTripOwner::Resolved(owner) = cached else {
        return OwnerCheck::Unknown;
    };
    if !owner.online_waybill {
        return OwnerCheck::NoOnlineWaybill;
    }
    let Some(badge) = badge.map(str::trim).filter(|badge| !badge.is_empty()) else {
        return OwnerCheck::NoBadge;
    };
    if owner.crew_badges.iter().any(|crew| crew.trim() == badge) {
        OwnerCheck::Owner
    } else {
        OwnerCheck::NotOwner
    }
}

async fn owner_check(
    data: &AppState,
    badge: Option<&str>,
    merchant_operating_city_id: &MerchantOperatingCityId,
    gtfs_id: &str,
    vehicle_no: &str,
) -> OwnerCheck {
    let cached = match get_vehicle_trip_owner(&data.redis, gtfs_id, vehicle_no).await {
        Ok(Some(cached)) => cached,
        Ok(None) => resolve_owner(data, merchant_operating_city_id, gtfs_id, vehicle_no).await,
        Err(err) => {
            warn!(gtfs_id, vehicle_no, error = ?err, "vehicle trip owner read failed");
            return OwnerCheck::Unknown;
        }
    };
    check_owner(&cached, badge)
}

async fn resolve_owner(
    data: &AppState,
    merchant_operating_city_id: &MerchantOperatingCityId,
    gtfs_id: &str,
    vehicle_no: &str,
) -> CachedTripOwner {
    let Some(resolve_url) = data.vehicle_trip_owner_resolve_url.as_ref() else {
        return CachedTripOwner::Unknown;
    };
    let request = VehicleTripOwnerReq {
        merchant_operating_city_id: merchant_operating_city_id.0.clone(),
        gtfs_id: gtfs_id.to_string(),
        vehicle_number: vehicle_no.to_string(),
    };
    let resolved = match timeout(
        Duration::from_millis(data.vehicle_trip_owner_resolve_timeout_ms),
        resolve_vehicle_trip_owner(resolve_url, &data.auth_api_key, request),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(AppError::RequestTimeout),
    };
    let (cached, expiry_secs) = match resolved {
        Ok(owner) => (
            CachedTripOwner::Resolved(owner),
            data.vehicle_trip_owner_cache_secs,
        ),
        Err(err) => {
            warn!(gtfs_id, vehicle_no, error = ?err, "vehicle trip owner resolve failed");
            (
                CachedTripOwner::Unknown,
                data.vehicle_trip_owner_failure_cache_secs,
            )
        }
    };
    if let Err(err) =
        set_vehicle_trip_owner(&data.redis, gtfs_id, vehicle_no, &cached, expiry_secs).await
    {
        warn!(gtfs_id, vehicle_no, error = ?err, "vehicle trip owner cache write failed");
    }
    cached
}

/// Forward bus-crew pings (`bus_conductor` / `bus_driver`) straight to the
/// per-fleet Kafka topic keyed by `gtfs_id`, bypassing the driver location
/// pipeline. `person_type`, `gtfs_id` and `vehicle_no` are passed as headers.
/// Returns whether the ping belonged to a crew trip. A shared cab with no run is
/// false: its driver can still be offered rides, so the caller also runs the
/// driver location pipeline for it.
pub async fn handle_driver_conductor_location_update(
    token: Token,
    data: Data<AppState>,
    request_body: Vec<UpdateDriverLocationRequest>,
    req_merchant_id: Option<MerchantId>,
    person_type_value: PersonType,
    gtfs_id: String,
    vehicle_no: String,
    route_code: Option<String>,
) -> Result<bool, AppError> {
    // Bus-crew path always processes locally, so the cloud_type from auth is ignored.
    let (driver_id, merchant_id, moc_id, _cloud_type, operator_badge_token) = if var("DEV").is_ok()
    {
        (
            DriverId(token.to_owned().inner()),
            req_merchant_id.unwrap_or_else(|| MerchantId("dev".to_string())),
            MerchantOperatingCityId("dev".to_string()),
            None,
            None,
        )
    } else {
        get_driver_id_from_authentication(
            &data.redis,
            &data.auth_url,
            &data.auth_api_key,
            &data.auth_token_expiry,
            &token,
        )
        .await?
    };

    // A shared cab's run is the driver's LTS ride, which driver-app starts and ends: its id is the
    // ping's trip, so the phone can't set it. With no ride, only the cab the driver backend has
    // this driver online in is forwarded, with no route, for gps-processor to guess one.
    let is_shared_cab = person_type_value == PersonType::SharedCabDriver;
    let mut on_crew_trip = true;
    let (trip_id, route_code) = if is_shared_cab {
        let ride = get_ride_details(&data.redis, &driver_id, &merchant_id).await?;
        // a run is registered as a bus ride; on any other ride the cab is not a shared cab
        let run_id = ride
            .as_ref()
            .filter(|ride| is_shared_cab_run(ride))
            .map(|ride| ride.ride_id.0.clone());
        on_crew_trip = run_id.is_some();
        let standby_plate = match ride {
            Some(_) => None,
            None => {
                get_shared_cab_standby_plate(
                    &data.redis,
                    data.secondary_redis.as_deref(),
                    &driver_id,
                )
                .await?
            }
        };
        match shared_cab_trip_and_route(run_id, standby_plate.as_deref(), &vehicle_no, route_code) {
            Some(trip_and_route) => trip_and_route,
            None => return Ok(false),
        }
    } else {
        (None, route_code)
    };

    // Bus-crew identity reuses the driver auth path; the authenticated
    // person id is recorded as the rate-limit subject.
    let bus_person_id = PersonId(driver_id.0.clone());

    let topic_for_gtfs = |gtfs_id: &str| -> Result<&str, AppError> {
        data.gtfs_id_to_topic
            .get(gtfs_id)
            .map(|s| s.as_str())
            .ok_or_else(|| {
                AppError::InvalidRequest(format!("no kafka topic configured for gtfs_id={gtfs_id}"))
            })
    };

    let now_secs = Utc::now().timestamp();

    let (person_type_tag, provider) = person_type_value.bus_kafka_tags().ok_or_else(|| {
        AppError::InvalidRequest("person_type must be bus_conductor or bus_driver".to_string())
    })?;
    let topic = topic_for_gtfs(&gtfs_id)?.to_string();

    let Some(last_entry) = request_body.last() else {
        return Ok(on_crew_trip);
    };
    let city = get_city(&last_entry.pt.lat, &last_entry.pt.lon, &data.polygon)?;
    sliding_window_limiter(
        &data.redis,
        &person_rate_limit_key(&merchant_id, &bus_person_id, &city),
        data.location_update_limit,
        data.location_update_interval as u32,
    )
    .await?;

    if person_type_value != PersonType::SharedCabDriver {
        let check = owner_check(
            &data,
            operator_badge_token.as_deref(),
            &moc_id,
            &gtfs_id,
            &vehicle_no,
        )
        .await;
        VEHICLE_TRIP_OWNER_CHECKS
            .with_label_values(&[gtfs_id.as_str(), check.as_str()])
            .inc();
        if !check.allows_forward() {
            debug!(
                gtfs_id = gtfs_id.as_str(),
                vehicle_no = vehicle_no.as_str(),
                driver_id = driver_id.0.as_str(),
                result = check.as_str(),
                "bus crew ping dropped, sender is not the vehicle trip owner"
            );
            return Ok(on_crew_trip);
        }
    }

    for entry in request_body.into_iter() {
        let payload = BusGpsUpdate {
            device_id: format!("{gtfs_id}:{vehicle_no}"),
            vehicle_no: vehicle_no.clone(),
            person_type: person_type_tag,
            gtfs_id: gtfs_id.clone(),
            route_code: route_code.clone(),
            trip_id: trip_id.clone(),
            driver_id: is_shared_cab.then(|| driver_id.0.clone()),
            lat: entry.pt.lat.0,
            lon: entry.pt.lon.0,
            timestamp: entry.ts.0.timestamp(),
            server_time: now_secs,
            provider,
            speed: forwardable_speed_kmph(entry.v),
        };

        crate::common::kafka::enqueue_to_kafka(
            &data.enqueue_producer,
            &data.enqueue_secondary_producer,
            &topic,
            &vehicle_no,
            &payload,
        );
    }

    Ok(on_crew_trip)
}

/// Forwards an online shared cab whose app sent no crew headers, under its city's fleet.
async fn forward_standby_shared_cab(
    data: &AppState,
    driver_id: &DriverId,
    merchant_operating_city_id: &MerchantOperatingCityId,
    locations: &[UpdateDriverLocationRequest],
) {
    let Some(gtfs_id) = data
        .shared_cab_gtfs_id_by_city
        .get(&merchant_operating_city_id.0)
    else {
        return;
    };
    let (Some(topic), Some((person_type, provider))) = (
        data.gtfs_id_to_topic.get(gtfs_id),
        PersonType::SharedCabDriver.bus_kafka_tags(),
    ) else {
        return;
    };
    let Ok(Some(vehicle_no)) =
        get_shared_cab_standby_plate(&data.redis, data.secondary_redis.as_deref(), driver_id).await
    else {
        return;
    };
    let now_secs = Utc::now().timestamp();
    for entry in locations {
        let payload = BusGpsUpdate {
            device_id: format!("{gtfs_id}:{vehicle_no}"),
            vehicle_no: vehicle_no.clone(),
            person_type,
            gtfs_id: gtfs_id.clone(),
            route_code: None,
            trip_id: None,
            driver_id: Some(driver_id.0.clone()),
            lat: entry.pt.lat.0,
            lon: entry.pt.lon.0,
            timestamp: entry.ts.0.timestamp(),
            server_time: now_secs,
            provider,
            speed: forwardable_speed_kmph(entry.v),
        };
        crate::common::kafka::enqueue_to_kafka(
            &data.enqueue_producer,
            &data.enqueue_secondary_producer,
            topic,
            &vehicle_no,
            &payload,
        );
    }
}

#[macros::measure_duration]
fn get_filtered_driver_locations(
    last_known_location: Option<&DriverLastKnownLocation>,
    mut locations: Vec<UpdateDriverLocationRequest>,
    min_location_accuracy: Accuracy,
    driver_location_accuracy_buffer: f64,
) -> (Vec<(UpdateDriverLocationRequest, LocationType)>, bool) {
    locations.dedup_by(|a, b| a.pt.lat == b.pt.lat && a.pt.lon == b.pt.lon);

    locations.into_iter().fold(
        (Vec::new(), false),
        |(mut acc_locations, mut any_location_unfiltered), location| {
            let location_type = if location.acc.or(Some(Accuracy(0.0)))
                <= Some(min_location_accuracy)
                && last_known_location
                    .map(|last_known_location| {
                        distance_between_in_meters(&last_known_location.location, &location.pt)
                            > driver_location_accuracy_buffer
                    })
                    .unwrap_or(true)
            {
                LocationType::UNFILTERED
            } else {
                LocationType::FILTERED
            };

            any_location_unfiltered =
                any_location_unfiltered || location_type == LocationType::UNFILTERED;

            acc_locations.push((location, location_type));

            (acc_locations, any_location_unfiltered)
        },
    )
}

/// Rate-limiter hits read ahead of time, together with the city they were read for.
type PrefetchedRateLimit = Option<(CityName, Option<Vec<i64>>)>;

/// Driver state read ahead of the per-driver lock in one pipelined round trip.
struct PrefetchedPingState {
    driver_details: Option<DriverAllDetails>,
    ride_details: Option<RideDetails>,
    rate_limit: PrefetchedRateLimit,
}

/// Reads the driver's stored details, ride details and, when possible, the
/// location-update rate-limiter hits in a single pipelined round trip.
///
/// The rate-limiter key depends on the city of the newest ping. `locations` must
/// already be sorted by timestamp: the newest ping is then also the ping that
/// survives the staleness filter (if any does), so the city computed here is the
/// city the limiter is later applied for. If the city cannot be resolved here,
/// the limiter hits are not prefetched and the limiter falls back to its own read.
///
/// Ride details used to be read right after taking the per-driver lock. That
/// lock only serialises location pings for a driver; ride status is written by
/// other endpoints that never take it, so reading it just before the lock is
/// equivalent.
async fn read_driver_ping_state(
    data: &Data<AppState>,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    locations: &[UpdateDriverLocationRequest],
) -> Result<PrefetchedPingState, AppError> {
    let prefetch_city = locations
        .last()
        .and_then(|location| get_city(&location.pt.lat, &location.pt.lon, &data.polygon).ok());
    let rate_limit_key = prefetch_city
        .as_ref()
        .map(|city| sliding_rate_limiter_key(driver_id, city, merchant_id));

    let state = get_driver_ping_state(
        &data.redis,
        driver_id,
        merchant_id,
        rate_limit_key.as_deref(),
    )
    .await?;

    Ok(PrefetchedPingState {
        driver_details: state.driver_details,
        ride_details: state.ride_details,
        rate_limit: prefetch_city.zip(state.rate_limit_hits),
    })
}

/// Checks the location-update sliding-window limit for `city` and returns the
/// write that records this hit, to be sent in the same pipeline as the lock.
///
/// Uses the hits prefetched by [`read_driver_ping_state`] when they were read for
/// the same city, and reads them from Redis otherwise. Returns
/// `HitsLimitExceeded` without writing anything when over the limit, as before.
async fn location_update_rate_limit_write(
    data: &Data<AppState>,
    driver_id: &DriverId,
    merchant_id: &MerchantId,
    city: &CityName,
    prefetched: PrefetchedRateLimit,
) -> Result<PendingSet, AppError> {
    let key = sliding_rate_limiter_key(driver_id, city, merchant_id);
    let hits = match prefetched {
        Some((prefetch_city, hits)) if &prefetch_city == city => hits,
        _ => data
            .redis
            .get_key::<Vec<i64>>(&key)
            .await
            .map_err(|err| AppError::InternalError(err.to_string()))?,
    };
    let frame_len = data.location_update_interval as u32;
    let new_hits = sliding_window_next_hits(&key, hits, data.location_update_limit, frame_len)?;
    let value =
        serde_json::to_string(&new_hits).map_err(|err| AppError::InternalError(err.to_string()))?;
    Ok(PendingSet {
        key,
        value,
        expiry: frame_len as i64,
    })
}

#[macros::measure_duration]
pub async fn update_driver_location_by_token(
    token: Token,
    vehicle_type: VehicleType,
    data: Data<AppState>,
    mut locations: Vec<UpdateDriverLocationRequest>,
    driver_mode: DriverMode,
    group_id: Option<String>,
    group_id2: Option<String>,
    req_merchant_id: Option<MerchantId>,
    req_headers: Vec<(String, String)>,
) -> Result<HttpResponse, AppError> {
    let current_ts = Utc::now();
    // Loop guard set by a sibling LTS deployment that forwarded this request
    // from another cloud — process locally instead of forwarding again.
    let is_forwarded_request = req_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("x-forwarded-from-cloud") && value == "true"
    });
    let (driver_id, merchant_id, merchant_operating_city_id, cloud_type, _) = if var("DEV").is_ok()
    {
        (
            DriverId(token.to_owned().inner()),
            req_merchant_id
                .clone()
                .unwrap_or_else(|| MerchantId("dev".to_string())),
            MerchantOperatingCityId("dev".to_string()),
            None,
            None,
        )
    } else {
        get_driver_id_from_authentication(
            &data.redis,
            &data.auth_url,
            &data.auth_api_key,
            &data.auth_token_expiry,
            &token,
        )
        .await?
    };

    // Cross-cloud routing: if the merchant's cloud (from auth) differs from
    // the cloud this LTS runs in, forward the raw request to the owning
    // cloud's LTS and skip local processing. The `is_forwarded_request` loop
    // guard ensures the receiving side always processes locally.
    if !is_forwarded_request {
        if let Some(cloud) = cloud_type {
            if data.cloud_type != CloudType::UNAVAILABLE
                && cloud != CloudType::UNAVAILABLE
                && cloud != data.cloud_type
            {
                if let Some(url) = data.cloud_lts_url_mapping.get(&cloud) {
                    info!(
                        tag = "[Cross Cloud Forwarding]",
                        "Forwarding location update for Driver Id : {:?} to driver cloud {} from current cloud {}",
                        &driver_id,
                        cloud,
                        data.cloud_type
                    );
                    forward_driver_location_to_cloud(
                        &data.forward_client,
                        url,
                        &req_headers,
                        &locations,
                    )
                    .await?;
                    return Ok(HttpResponse::Ok().finish());
                }
            }
        }
    }

    if locations.len() > data.batch_size as usize {
        warn!(
            "Way points more than {} points => {} points",
            data.batch_size,
            locations.len()
        );
    }

    locations.sort_by(|a, b| {
        let TimeStamp(a_ts) = a.ts;
        let TimeStamp(b_ts) = b.ts;
        (a_ts).cmp(&b_ts)
    });

    let PrefetchedPingState {
        driver_details: driver_location_details,
        ride_details: driver_ride_details,
        rate_limit: prefetched_rate_limit,
    } = read_driver_ping_state(&data, &driver_id, &merchant_id, &locations).await?;

    if let Some(driver_location_details) = driver_location_details.as_ref() {
        let curr_time = TimeStamp(Utc::now());

        if driver_location_details.blocked_till > Some(curr_time) {
            return Err(AppError::DriverBlocked);
        }
    }

    let locations: Vec<UpdateDriverLocationRequest> = locations
        .into_iter()
        .filter(|location| {
            driver_location_details
                .as_ref()
                .map(|driver_location_details| {
                    location.ts >= driver_location_details.driver_last_known_location.timestamp
                })
                .unwrap_or(true)
        })
        .collect();

    let latest_driver_location = if let Some(location) = locations.last() {
        location.to_owned()
    } else {
        return Ok(HttpResponse::Ok().finish());
    };

    info!(
        tag = "[Location Updates]",
        "Got location updates for Driver Id : {:?} : {:?}", &driver_id, &locations
    );

    let city = get_city(
        &latest_driver_location.pt.lat,
        &latest_driver_location.pt.lon,
        &data.polygon,
    )?;

    let rate_limit_write = location_update_rate_limit_write(
        &data,
        &driver_id,
        &merchant_id,
        &city,
        prefetched_rate_limit,
    )
    .await?;

    let names_person_type = req_headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("person-type"));
    let standby = (driver_ride_details.is_none()
        && !names_person_type
        && data
            .shared_cab_gtfs_id_by_city
            .contains_key(&merchant_operating_city_id.0))
    .then(|| {
        (
            driver_id.clone(),
            merchant_operating_city_id.clone(),
            locations.clone(),
        )
    });

    with_lock_redis_after_set(
        &data.redis,
        driver_processing_location_update_lock_key(&driver_id, &merchant_id, &city),
        60,
        Some(rate_limit_write),
        process_driver_locations,
        (
            data.clone(),
            locations,
            latest_driver_location,
            TimeStamp(current_ts),
            driver_location_details,
            driver_ride_details,
            driver_id,
            merchant_id,
            merchant_operating_city_id,
            vehicle_type,
            city,
            driver_mode,
            group_id,
            group_id2,
        ),
    )
    .await?;
    if let Some((driver_id, city_id, locations)) = standby {
        forward_standby_shared_cab(&data, &driver_id, &city_id, &locations).await;
    }
    Ok(HttpResponse::Ok().finish())
}

/// Simplified version for external GPS providers that already have driver_id
/// No token authentication needed
#[macros::measure_duration]
pub async fn update_driver_location(
    driver_id: DriverId,
    merchant_id: MerchantId,
    vehicle_type: VehicleType,
    data: Data<AppState>,
    mut locations: Vec<UpdateDriverLocationRequest>,
    driver_mode: DriverMode,
    group_id: Option<String>,
) -> Result<HttpResponse, AppError> {
    let current_ts = Utc::now();

    // For external GPS, we skip authentication since driver_id is already from cache
    let merchant_operating_city_id = MerchantOperatingCityId("default".to_string());

    if locations.len() > data.batch_size as usize {
        warn!(
            "Way points more than {} points => {} points",
            data.batch_size,
            locations.len()
        );
    }

    locations.sort_by(|a, b| {
        let TimeStamp(a_ts) = a.ts;
        let TimeStamp(b_ts) = b.ts;
        (a_ts).cmp(&b_ts)
    });

    let PrefetchedPingState {
        driver_details: driver_location_details,
        ride_details: driver_ride_details,
        rate_limit: prefetched_rate_limit,
    } = read_driver_ping_state(&data, &driver_id, &merchant_id, &locations).await?;

    if let Some(driver_location_details) = driver_location_details.as_ref() {
        let curr_time = TimeStamp(Utc::now());

        if driver_location_details.blocked_till > Some(curr_time) {
            return Err(AppError::DriverBlocked);
        }
    }

    let locations: Vec<UpdateDriverLocationRequest> = locations
        .into_iter()
        .filter(|location| {
            driver_location_details
                .as_ref()
                .map(|driver_location_details| {
                    location.ts >= driver_location_details.driver_last_known_location.timestamp
                })
                .unwrap_or(true)
        })
        .collect();

    let latest_driver_location = if let Some(location) = locations.last() {
        location.to_owned()
    } else {
        return Ok(HttpResponse::Ok().finish());
    };

    info!(
        tag = "[Location Updates]",
        "Got location updates for Driver Id : {:?} : {:?}", &driver_id, &locations
    );

    let city = get_city(
        &latest_driver_location.pt.lat,
        &latest_driver_location.pt.lon,
        &data.polygon,
    )?;

    let rate_limit_write = location_update_rate_limit_write(
        &data,
        &driver_id,
        &merchant_id,
        &city,
        prefetched_rate_limit,
    )
    .await?;

    with_lock_redis_after_set(
        &data.redis,
        driver_processing_location_update_lock_key(&driver_id, &merchant_id, &city),
        60,
        Some(rate_limit_write),
        process_driver_locations,
        (
            data.clone(),
            locations,
            latest_driver_location,
            TimeStamp(current_ts),
            driver_location_details,
            driver_ride_details,
            driver_id,
            merchant_id,
            merchant_operating_city_id,
            vehicle_type,
            city,
            driver_mode,
            group_id,
            None, // group_id2
        ),
    )
    .await?;
    Ok(HttpResponse::Ok().finish())
}

/// Driver flipped to OFFLINE. Drop them from any queue they were tracked in
/// and clear the tracking entry so a subsequent in-fence ping (after they go
/// back ONLINE) re-enters fresh. last_ts is intentionally left untouched —
/// its TTL gives them a recovery window where coming back online preserves
/// their original rank via the drainer's stored-ts ZADD path. All steps are
/// best-effort: failures are logged but don't propagate.
async fn handle_driver_offline_queue_cleanup(
    redis: &RedisConnectionPool,
    merchant_id: &str,
    driver_id: &str,
) {
    let tracking = match get_driver_queue_tracking(redis, merchant_id, driver_id).await {
        Ok(t) => t,
        Err(err) => {
            error!(tag = "[Offline Queue Cleanup]", driver_id = %driver_id, error = %err);
            return;
        }
    };
    // Already evicted by some other path (hysteresis / switch / manual /
    // earlier OFFLINE ping) — nothing to do, and skip writing a second
    // exit:offline event.
    let Some(tracking) = tracking else {
        return;
    };
    if let Err(err) = remove_driver_from_queue(
        redis,
        &tracking.special_location_id,
        &tracking.vehicle_type,
        driver_id,
    )
    .await
    {
        error!(tag = "[Offline Queue Cleanup ZREM]", driver_id = %driver_id, error = %err);
    }
    if let Err(err) = delete_driver_queue_tracking(redis, merchant_id, driver_id).await {
        error!(tag = "[Offline Queue Cleanup DEL]", driver_id = %driver_id, error = %err);
    }
    if let Err(err) = append_rank_history_event(
        redis,
        merchant_id,
        driver_id,
        Utc::now().timestamp() as f64,
        "exit:offline",
    )
    .await
    {
        error!(tag = "[Offline Queue Cleanup History]", driver_id = %driver_id, error = %err);
    }
    QUEUE_EVICTIONS
        .with_label_values(&["offline", &tracking.special_location_id, ""])
        .inc();
}

fn detection_callback_api_key<'a>(callback_url: &Url, data: &'a AppState) -> &'a str {
    if callback_url.host_str() == data.rider_auth_url.host_str()
        && callback_url.port_or_known_default() == data.rider_auth_url.port_or_known_default()
    {
        &data.rider_auth_api_key
    } else {
        &data.auth_api_key
    }
}

#[macros::measure_duration]
#[allow(clippy::type_complexity)]
async fn process_driver_locations(
    args: (
        Data<AppState>,
        Vec<UpdateDriverLocationRequest>,
        UpdateDriverLocationRequest,
        TimeStamp,
        Option<DriverAllDetails>,
        Option<RideDetails>,
        DriverId,
        MerchantId,
        MerchantOperatingCityId,
        VehicleType,
        CityName,
        DriverMode,
        Option<String>,
        Option<String>,
    ),
) -> Result<(), AppError> {
    let (
        data,
        locations,
        latest_driver_location,
        current_ts,
        driver_location_details,
        driver_ride_details,
        driver_id,
        merchant_id,
        merchant_operating_city_id,
        vehicle_type,
        city,
        driver_mode,
        group_id,
        group_id2,
    ) = args;

    // OFFLINE pings are a state-change signal: evict the driver from any
    // queue they were sitting in (last_ts retained for grace re-entry). Done
    // before the drainer push so we don't race a same-tick Enter that would
    // re-add them. `is_offline` then suppresses the drainer push below — an
    // OFFLINE driver shouldn't appear in nearby-driver buckets either.
    let is_offline = matches!(driver_mode, DriverMode::OFFLINE);
    if is_offline {
        handle_driver_offline_queue_cleanup(&data.redis, &merchant_id.0, &driver_id.0).await;
    }

    let driver_ride_id = driver_ride_details
        .as_ref()
        .map(|ride_details| ride_details.ride_id.to_owned());

    let driver_ride_status = driver_ride_details
        .as_ref()
        .map(|ride_details| ride_details.ride_status.to_owned());

    let driver_ride_info = driver_ride_details
        .as_ref()
        .map(|ride_details| ride_details.ride_info.to_owned())
        .flatten();

    let driver_ride_notification_status = driver_location_details
        .as_ref()
        .map(|ride_details| ride_details.ride_notification_status)
        .flatten();

    let driver_pickup_distance = driver_location_details
        .as_ref()
        .map(|ride_details| ride_details.driver_pickup_distance)
        .flatten();

    let driver_last_known_location =
        driver_location_details
            .as_ref()
            .map(|driver_location_details| {
                driver_location_details
                    .driver_last_known_location
                    .to_owned()
            });

    let TimeStamp(latest_driver_location_ts) = latest_driver_location.ts;
    let latest_driver_location_ts = if latest_driver_location_ts > current_ts.inner() {
        warn!(
            "Latest driver location timestamp in future => {}, Switching to current time => {}",
            latest_driver_location_ts,
            current_ts.inner()
        );
        current_ts
    } else {
        TimeStamp(latest_driver_location_ts)
    };

    if let Some(config) = &data.driver_online_time {
        if let Err(err) = record_driver_online_time(
            &data.redis,
            &merchant_id,
            &driver_id,
            &latest_driver_location_ts,
            &driver_mode,
            config,
        )
        .await
        {
            warn!(
                tag = "[Driver Online Time]",
                "Failed to record for {driver_id:?}: {err:?}"
            );
        }
    }

    let base_vehicle_type = get_base_vehicle_type(&vehicle_type);

    let route = if let Some(RideInfo::Bus { route_code, .. }) = driver_ride_info.as_ref() {
        data.routes.read().await.get(route_code).cloned()
    } else {
        None
    };

    let ride_stops = driver_ride_info
        .as_ref()
        .and_then(|ride_info| match ride_info {
            RideInfo::Car { ride_stops, .. } => ride_stops.as_ref(),
            RideInfo::Bus { .. } => None,
            RideInfo::Pilot { .. } => None,
        });

    let (
        detection_state,
        anti_detection_state,
        violation_trigger_flag,
        violation_detection_requests,
    ): (
        ViolationDetectionStateMap,
        ViolationDetectionStateMap,
        ViolationDetectionTriggerMap,
        Vec<(Url, ViolationDetectionReq)>,
    ) = {
        if let (Some(ride_status), Some(ride_id)) = (
            driver_location_details
                .as_ref()
                .and_then(|d| d.ride_status.clone()),
            driver_ride_id.as_ref(),
        ) {
            DetectionType::iter().fold(
                (
                    driver_location_details
                        .as_ref()
                        .map(|driver_location_details| {
                            driver_location_details.detection_state.to_owned()
                        })
                        .flatten()
                        .unwrap_or_default(),
                    driver_location_details
                        .as_ref()
                        .map(|driver_location_details| {
                            driver_location_details.anti_detection_state.to_owned()
                        })
                        .flatten()
                        .unwrap_or_default(),
                    driver_location_details
                        .as_ref()
                        .map(|driver_location_details| {
                            driver_location_details.violation_trigger_flag.to_owned()
                        })
                        .flatten()
                        .unwrap_or_default(),
                    Vec::new(),
                ),
                |(
                    mut detection_violation_state_map,
                    mut detection_anti_violation_state_map,
                    mut violation_trigger_flag_map,
                    mut violation_detection_requests,
                ),
                 detection_type| {
                    let context = DetectionContext {
                        ride_id: ride_id.clone(),
                        driver_id: driver_id.clone(),
                        location: latest_driver_location.pt.clone(),
                        timestamp: latest_driver_location_ts.clone(),
                        speed: latest_driver_location
                            .v
                            .map(|v| SpeedInMeterPerSecond(v.inner())),
                        ride_status: ride_status.to_owned(),
                        ride_info: driver_ride_info.clone(),
                        vehicle_type: vehicle_type.to_owned(),
                        accuracy: latest_driver_location.acc.unwrap_or(Accuracy(0.0)),
                        route: route.as_ref(),
                        ride_stops: ride_stops,
                    };

                    if let (
                        Some(detection_violation_config),
                        Some(detection_anti_violation_config),
                    ) = (
                        data.detection_violation_config
                            .get(&base_vehicle_type)
                            .and_then(|ride_status_map| ride_status_map.get(&ride_status))
                            .and_then(|inner_map| inner_map.get(&detection_type)),
                        data.detection_anti_violation_config
                            .get(&base_vehicle_type)
                            .and_then(|ride_status_map| ride_status_map.get(&ride_status))
                            .and_then(|inner_map| inner_map.get(&detection_type)),
                    ) {
                        // Skip detection if accuracy is poor
                        if context.accuracy > data.min_location_accuracy {
                            return (
                                detection_violation_state_map,
                                detection_anti_violation_state_map,
                                violation_trigger_flag_map,
                                violation_detection_requests,
                            );
                        }

                        if let (
                            Some(detection_violation_state),
                            Some(detection_anti_violation_state),
                            violation_trigger_flag,
                            violation_detection_req,
                        ) = check(
                            detection_violation_config,
                            detection_anti_violation_config,
                            context,
                            detection_violation_state_map.get(&detection_type).cloned(),
                            detection_anti_violation_state_map
                                .get(&detection_type)
                                .cloned(),
                            violation_trigger_flag_map
                                .get(&detection_type)
                                .cloned()
                                .flatten(),
                        ) {
                            detection_violation_state_map
                                .insert(detection_type.clone(), detection_violation_state);
                            detection_anti_violation_state_map
                                .insert(detection_type.clone(), detection_anti_violation_state);
                            violation_trigger_flag_map
                                .insert(detection_type.clone(), violation_trigger_flag);

                            if detection_violation_config.enabled
                                && detection_anti_violation_config.enabled
                            {
                                if let Some(violation_detection_request) = violation_detection_req {
                                    violation_detection_requests.push((
                                        detection_violation_config
                                            .detection_callback_url
                                            .to_owned(),
                                        violation_detection_request,
                                    ))
                                }
                            }
                        }
                    }
                    (
                        detection_violation_state_map,
                        detection_anti_violation_state_map,
                        violation_trigger_flag_map,
                        violation_detection_requests,
                    )
                },
            )
        } else {
            (
                HashMap::default(),
                HashMap::default(),
                HashMap::default(),
                Vec::new(),
            )
        }
    };

    let (stop_detected, stop_detection) =
        if let Some(stop_detection_config) = data.stop_detection.get(&base_vehicle_type) {
            let stop_detection_config = match driver_ride_status {
                Some(RideStatus::NEW) => stop_detection_config.get(&RideStatus::NEW),
                Some(RideStatus::INPROGRESS) => stop_detection_config.get(&RideStatus::INPROGRESS),
                _ => None,
            };
            if let Some(config) = stop_detection_config {
                if driver_ride_status == Some(RideStatus::NEW)
                    || (config.enable_onride_stop_detection
                        && driver_ride_status == Some(RideStatus::INPROGRESS))
                {
                    detect_stop(
                        driver_location_details
                            .as_ref()
                            .map(|driver_location_details| {
                                driver_location_details.stop_detection.to_owned()
                            })
                            .flatten(),
                        DriverLocation {
                            location: latest_driver_location.pt.to_owned(),
                            timestamp: latest_driver_location.ts,
                        },
                        latest_driver_location.v,
                        config,
                    )
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

    let (
        driver_ride_notification_status,
        is_driver_ride_notification_status_changed,
        driver_pickup_distance,
    ) = async {
        if let Some(RideInfo::Car {
            pickup_location,
            min_distance_between_two_points: _,
            ride_stops: _,
            is_manual_arrival,
            drop_location,
        }) = driver_ride_info.as_ref()
        {
            let is_manual_arrival = is_manual_arrival.unwrap_or(false);
            let pickup_distance =
                distance_between_in_meters(pickup_location, &latest_driver_location.pt);
            if driver_ride_status == Some(RideStatus::INPROGRESS) {
                if let (Some(drop_location), Some(drop_threshold)) = (
                    drop_location.as_ref(),
                    data.drop_arriving_notification_threshold,
                ) {
                    if RideNotificationStatus::DriverReachingDestination
                        > driver_ride_notification_status.unwrap_or(RideNotificationStatus::Idle)
                        && distance_between_in_meters(drop_location, &latest_driver_location.pt)
                            <= drop_threshold
                    {
                        return (
                            Some(RideNotificationStatus::DriverReachingDestination),
                            true,
                            driver_pickup_distance.or(Some(Meters(pickup_distance as u32))),
                        );
                    }
                }
            }
            if let Some(ride_notification_status) = driver_ride_notification_status {
                if let Some(driver_pickup_distance) = driver_pickup_distance {
                    if std::cmp::max(
                        std::cmp::max(
                            driver_pickup_distance.inner().saturating_sub(50),
                            data.pickup_notification_threshold as u32,
                        ),
                        std::cmp::max(
                            data.arriving_notification_threshold as u32,
                            data.pickup_instruction_notification_threshold as u32,
                        ),
                    ) as f64
                        > pickup_distance
                    {
                        if !is_manual_arrival
                            && pickup_distance <= data.pickup_notification_threshold
                            && RideNotificationStatus::DriverReached > ride_notification_status
                            && get_distance_matrix(
                                &[pickup_location.to_owned()],
                                &[latest_driver_location.pt.to_owned()],
                                &data.osrm_distance_matrix_base_url,
                            )
                            .await
                            .map(|res| {
                                res.distances
                                    .get(0)
                                    .and_then(|distances| {
                                        distances.get(0).map(|distance| {
                                            distance <= &data.pickup_notification_threshold
                                        })
                                    })
                                    .unwrap_or(true)
                            })
                            .unwrap_or(true)
                        {
                            return (
                                Some(RideNotificationStatus::DriverReached),
                                true,
                                Some(driver_pickup_distance),
                            );
                        } else if pickup_distance <= data.arriving_notification_threshold
                            && RideNotificationStatus::DriverReaching > ride_notification_status
                        {
                            return (
                                Some(RideNotificationStatus::DriverReaching),
                                true,
                                Some(driver_pickup_distance),
                            );
                        } else if pickup_distance <= data.pickup_instruction_notification_threshold
                            && RideNotificationStatus::DriverPickupInstruction
                                > ride_notification_status
                        {
                            return (
                                Some(RideNotificationStatus::DriverPickupInstruction),
                                true,
                                Some(driver_pickup_distance),
                            );
                        } else if RideNotificationStatus::DriverOnTheWay > ride_notification_status
                        {
                            return (
                                Some(RideNotificationStatus::DriverOnTheWay),
                                true,
                                Some(driver_pickup_distance),
                            );
                        }
                    }
                    (
                        driver_ride_notification_status,
                        false,
                        Some(driver_pickup_distance),
                    )
                } else {
                    (
                        Some(ride_notification_status),
                        false,
                        Some(Meters(pickup_distance as u32)),
                    )
                }
            } else {
                (
                    Some(RideNotificationStatus::Idle),
                    false,
                    Some(Meters(pickup_distance as u32)),
                )
            }
        } else {
            (None, false, None)
        }
    }
    .await;

    let (locations, upcoming_stops_with_eta) = match driver_ride_info.as_ref() {
        Some(RideInfo::Bus {
            route_code,
            bus_number,
            ..
        }) => {
            let mut all_tasks: Vec<Pin<Box<dyn Future<Output = Result<(), AppError>>>>> =
                Vec::new();

            let is_blacklist_for_bus_depot = latest_driver_location.acc.is_some_and(|acc| {
                acc.inner() < data.driver_location_accuracy_buffer
                    && is_within_polygon(
                        &latest_driver_location.pt.lat,
                        &latest_driver_location.pt.lon,
                        &data.bus_depot_polygon,
                    )
            });

            let vehicle_route_location =
                get_route_location_by_vehicle_number(&data.redis, &route_code, &bus_number).await?;

            let prev_upcoming_stops_with_eta = vehicle_route_location
                .as_ref()
                .map(|vehicle_route_location| vehicle_route_location.upcoming_stops.to_owned())
                .flatten();

            let upcoming_stops = if !is_blacklist_for_bus_depot {
                route.as_ref().and_then(|route| {
                    get_upcoming_stops_by_route_code(
                        prev_upcoming_stops_with_eta.to_owned(),
                        route,
                        &latest_driver_location.pt,
                    )
                    .ok()
                })
            } else {
                None
            };

            let upcoming_stops_with_eta = if !is_blacklist_for_bus_depot {
                let upcoming_stops_with_eta = if let Some(upcoming_stops) = upcoming_stops.as_ref()
                {
                    estimated_upcoming_stops_eta(prev_upcoming_stops_with_eta, upcoming_stops)
                } else {
                    None
                };

                let set_route_location = |upcoming_stops_with_eta| async {
                    set_route_location(
                        &data.redis,
                        &route_code,
                        &bus_number,
                        &latest_driver_location.pt,
                        &latest_driver_location.v,
                        &latest_driver_location_ts,
                        driver_ride_status.to_owned(),
                        upcoming_stops_with_eta,
                    )
                    .await?;
                    Ok(())
                };
                all_tasks.push(Box::pin(set_route_location(
                    upcoming_stops_with_eta.to_owned(),
                )));

                upcoming_stops_with_eta
            } else {
                let remove_route_location = async {
                    remove_route_location(&data.redis, &route_code, &bus_number).await?;
                    Ok(())
                };
                all_tasks.push(Box::pin(remove_route_location));

                None
            };

            let set_driver_last_location_update = async {
                set_driver_last_location_update(
                    &data.redis,
                    &data.last_location_timstamp_expiry,
                    &driver_id,
                    &merchant_id,
                    &latest_driver_location.pt,
                    &latest_driver_location_ts,
                    &None,
                    stop_detection,
                    &driver_ride_status,
                    &driver_ride_notification_status,
                    &Some(detection_state),
                    &Some(anti_detection_state),
                    &Some(violation_trigger_flag),
                    &driver_pickup_distance,
                    &None,
                    &Some(vehicle_type.clone()),
                    &group_id,
                    &group_id2,
                )
                .await?;
                Ok(())
            };
            all_tasks.push(Box::pin(set_driver_last_location_update));

            if !is_offline {
                let send_driver_location_to_drainer = async {
                    // Best-effort: this only decides whether to *also* write into a cohort
                    // tag's dedicated bucket, alongside the normal vehicle-type write below,
                    // which must not be blocked by a transient Redis issue on this optional
                    // check. Fail soft to "no matched tags" rather than failing the whole ping.
                    let matched_tags = get_matched_cohort_tags(
                        &data.redis,
                        data.secondary_redis.as_deref(),
                        &driver_id,
                    )
                    .await
                    .unwrap_or_else(|err| {
                        error!(tag = "[Cohort Tag Match]", driver_id = ?driver_id, error = %err);
                        Vec::new()
                    });
                    let _ = &data
                        .sender
                        .send((
                            Dimensions {
                                merchant_id: merchant_id.to_owned(),
                                city: city.to_owned(),
                                vehicle_type: vehicle_type.to_owned(),
                                created_at: Utc::now(),
                                merchant_operating_city_id: merchant_operating_city_id.to_owned(),
                                matched_tags,
                            },
                            latest_driver_location.pt.lat,
                            latest_driver_location.pt.lon,
                            current_ts,
                            latest_driver_location_ts.to_owned(),
                            driver_id.to_owned(),
                        ))
                        .await
                        .map_err(|err| AppError::DrainerPushFailed(err.to_string()))?;
                    Ok(())
                };
                all_tasks.push(Box::pin(send_driver_location_to_drainer));
            }

            join_all(all_tasks)
                .await
                .into_iter()
                .try_for_each(Result::from)?;

            (
                locations
                    .into_iter()
                    .map(|loc| (loc, LocationType::UNFILTERED))
                    .collect(),
                upcoming_stops_with_eta,
            )
        }
        _ => {
            let mut all_tasks: Vec<Pin<Box<dyn Future<Output = Result<(), AppError>>>>> =
                Vec::new();

            // TODO: When the new special location API is released, remove this old blacklist logic and use the new implementation (see SPECIAL_LOCATION_DRIVERS_PLAN.md).
            let is_blacklist_for_special_zone = data.blacklist_merchants.contains(&merchant_id)
                && is_within_polygon(
                    &latest_driver_location.pt.lat,
                    &latest_driver_location.pt.lon,
                    &data.blacklist_polygon,
                );

            if !is_blacklist_for_special_zone && !is_offline {
                let send_driver_location_to_drainer = async {
                    // Best-effort: this only decides whether to *also* write into a cohort
                    // tag's dedicated bucket, alongside the normal vehicle-type write below,
                    // which must not be blocked by a transient Redis issue on this optional
                    // check. Fail soft to "no matched tags" rather than failing the whole ping.
                    let matched_tags = get_matched_cohort_tags(
                        &data.redis,
                        data.secondary_redis.as_deref(),
                        &driver_id,
                    )
                    .await
                    .unwrap_or_else(|err| {
                        error!(tag = "[Cohort Tag Match]", driver_id = ?driver_id, error = %err);
                        Vec::new()
                    });
                    let _ = &data
                        .sender
                        .send((
                            Dimensions {
                                merchant_id: merchant_id.to_owned(),
                                city: city.to_owned(),
                                vehicle_type: vehicle_type.to_owned(),
                                created_at: Utc::now(),
                                merchant_operating_city_id: merchant_operating_city_id.to_owned(),
                                matched_tags,
                            },
                            latest_driver_location.pt.lat,
                            latest_driver_location.pt.lon,
                            current_ts,
                            latest_driver_location_ts.to_owned(),
                            driver_id.to_owned(),
                        ))
                        .await
                        .map_err(|err| AppError::DrainerPushFailed(err.to_string()))?;
                    Ok(())
                };
                all_tasks.push(Box::pin(send_driver_location_to_drainer));
            }

            let driver_location_accuracy_buffer_to_use: f64 = match driver_ride_info {
                Some(RideInfo::Car {
                    min_distance_between_two_points,
                    ..
                }) => min_distance_between_two_points
                    .map(|x| x as f64)
                    .unwrap_or(data.driver_location_accuracy_buffer),
                _ => data.driver_location_accuracy_buffer,
            };

            let (locations, any_location_unfiltered) = if let Some(RideStatus::INPROGRESS)
            | Some(RideStatus::NEW) =
                driver_ride_status.as_ref()
            {
                let (locations, any_location_unfiltered) = get_filtered_driver_locations(
                    driver_last_known_location.as_ref(),
                    locations,
                    data.min_location_accuracy,
                    driver_location_accuracy_buffer_to_use,
                );
                if !locations.is_empty() {
                    if locations.len() > data.batch_size as usize {
                        warn!(
                            "On Ride Way points more than {} points after filtering => {} points",
                            data.batch_size,
                            locations.len()
                        );
                    }
                } else {
                    warn!(
                        "All On Ride Way Points got filtered, batch size: {}, location_len: {} ",
                        data.batch_size,
                        locations.len()
                    );
                }
                (locations, any_location_unfiltered)
            } else {
                (
                    locations
                        .into_iter()
                        .map(|loc| (loc, LocationType::UNFILTERED))
                        .collect(),
                    true,
                )
            };

            let (driver_location, driver_location_timestamp) = if any_location_unfiltered {
                // When few unfiltered locations are present
                (&latest_driver_location.pt, &latest_driver_location_ts)
            } else {
                // When all locations are filtered
                if let Some(driver_last_known_location) = driver_last_known_location.as_ref() {
                    (
                        &driver_last_known_location.location,
                        &driver_last_known_location.timestamp,
                    )
                } else {
                    (&latest_driver_location.pt, &latest_driver_location_ts)
                }
            };

            let set_driver_last_location_update = async {
                set_driver_last_location_update(
                    &data.redis,
                    &data.last_location_timstamp_expiry,
                    &driver_id,
                    &merchant_id,
                    driver_location,
                    driver_location_timestamp,
                    &None::<TimeStamp>,
                    stop_detection,
                    &driver_ride_status,
                    &driver_ride_notification_status,
                    &Some(detection_state),
                    &Some(anti_detection_state),
                    &Some(violation_trigger_flag),
                    &driver_pickup_distance,
                    &latest_driver_location.bear,
                    &Some(vehicle_type.clone()),
                    &group_id,
                    &group_id2,
                )
                .await?;
                Ok(())
            };
            all_tasks.push(Box::pin(set_driver_last_location_update));

            if any_location_unfiltered {
                let geo_entries = locations
                    .iter()
                    .filter_map(|(loc, location_type)| match location_type {
                        LocationType::UNFILTERED => Some(LocationUpdate {
                            lat: loc.pt.lat,
                            lon: loc.pt.lon,
                            ts: Some(loc.ts.0.timestamp()),
                            acc: loc.acc,
                        }),
                        LocationType::FILTERED => None,
                    })
                    .collect::<Vec<LocationUpdate>>();

                match (driver_ride_status.as_ref(), driver_ride_id.as_ref()) {
                    (Some(RideStatus::INPROGRESS), Some(ride_id)) => {
                        let on_ride_driver_locations_count = get_on_ride_driver_locations_count(
                            &data.redis,
                            &driver_id.clone(),
                            &merchant_id,
                        )
                        .await?;

                        if on_ride_driver_locations_count + geo_entries.len() as i64
                            > data.batch_size
                        {
                            let mut on_ride_driver_locations =
                                get_on_ride_driver_locations_and_delete(
                                    &data.redis,
                                    &driver_id,
                                    &merchant_id,
                                    on_ride_driver_locations_count,
                                )
                                .await?;
                            on_ride_driver_locations.extend(geo_entries);

                            let bulk_location_update_dobpp = async {
                                bulk_location_update_dobpp(
                                    &data.bulk_location_callback_url,
                                    ride_id.to_owned(),
                                    driver_id.to_owned(),
                                    on_ride_driver_locations
                                        .into_iter()
                                        .map(|dl| LocationUpdate {
                                            lat: dl.lat,
                                            lon: dl.lon,
                                            ts: dl.ts,
                                            acc: dl.acc,
                                        })
                                        .collect(),
                                    &data.auth_api_key,
                                )
                                .await
                                .map_err(|err| {
                                    AppError::DriverBulkLocationUpdateFailed(err.message())
                                })?;
                                Ok(())
                            };
                            all_tasks.push(Box::pin(bulk_location_update_dobpp));
                        } else {
                            let push_on_ride_driver_locations = async {
                                let ride_expiry = ride_key_ttl(
                                    Utc::now().timestamp(),
                                    driver_ride_details
                                        .as_ref()
                                        .and_then(|ride_details| ride_details.expected_end_ts),
                                    data.redis_expiry,
                                );
                                push_on_ride_driver_locations(
                                    &data.redis,
                                    &driver_id,
                                    &merchant_id,
                                    geo_entries,
                                    &ride_expiry,
                                )
                                .await?;
                                Ok(())
                            };
                            all_tasks.push(Box::pin(push_on_ride_driver_locations));
                        }
                    }
                    (Some(RideStatus::NEW), Some(ride_id)) => {
                        let on_pickup_driver_locations_count =
                            get_on_pickup_driver_locations_count(
                                &data.redis,
                                &driver_id.clone(),
                                &merchant_id,
                            )
                            .await?;

                        if on_pickup_driver_locations_count + geo_entries.len() as i64
                            > data.batch_size
                        {
                            let mut on_pickup_driver_locations =
                                get_on_pickup_driver_locations_and_delete(
                                    &data.redis,
                                    &driver_id,
                                    &merchant_id,
                                    on_pickup_driver_locations_count,
                                )
                                .await?;
                            on_pickup_driver_locations.extend(geo_entries);

                            let bulk_location_update_pickup_dobpp = async {
                                bulk_location_update_pickup_dobpp(
                                    &data.bulk_location_pickup_callback_url,
                                    ride_id.to_owned(),
                                    driver_id.to_owned(),
                                    on_pickup_driver_locations
                                        .into_iter()
                                        .map(|dl| LocationUpdate {
                                            lat: dl.lat,
                                            lon: dl.lon,
                                            ts: dl.ts,
                                            acc: dl.acc,
                                        })
                                        .collect(),
                                    &data.auth_api_key,
                                )
                                .await
                                .map_err(|err| {
                                    AppError::DriverBulkLocationUpdateFailed(err.message())
                                })?;
                                Ok(())
                            };
                            all_tasks.push(Box::pin(bulk_location_update_pickup_dobpp));
                        } else {
                            let push_on_pickup_driver_locations = async {
                                push_on_pickup_driver_locations(
                                    &data.redis,
                                    &driver_id,
                                    &merchant_id,
                                    geo_entries,
                                    &data.redis_expiry,
                                )
                                .await?;
                                Ok(())
                            };
                            all_tasks.push(Box::pin(push_on_pickup_driver_locations));
                        }
                    }
                    _ => {}
                }
            }

            join_all(all_tasks)
                .await
                .into_iter()
                .try_for_each(Result::from)?;

            (locations, None)
        }
    };

    Arbiter::current().spawn(async move {
        match driver_ride_info {
            Some(RideInfo::Pilot { .. }) => {}
            Some(RideInfo::Bus {
                source,
                destination,
                ..
            }) => {
                match driver_ride_status {
                    Some(RideStatus::NEW) => {
                        if let (Some(source), Some(ride_id), Some(upcoming_stops_with_eta)) = (
                            source,
                            driver_ride_id.as_ref(),
                            upcoming_stops_with_eta.as_ref(),
                        ) {
                            if let Some(upcoming_stop_with_eta) = upcoming_stops_with_eta.first() {
                                if latest_driver_location.acc.is_some_and(|Accuracy(acc)| {
                                    acc < data.driver_location_accuracy_buffer
                                }) && distance_between_in_meters(
                                    &source,
                                    &latest_driver_location.pt,
                                ) > data.driver_source_departed_buffer
                                    && upcoming_stop_with_eta
                                        .stop
                                        .distance_from_previous_intermediate_stop
                                        .inner() as f64
                                        > data.driver_source_departed_buffer
                                {
                                    let _ = driver_source_departed(
                                        &data.driver_source_departed_callback_url,
                                        &latest_driver_location.pt,
                                        ride_id.to_owned(),
                                        driver_id.to_owned(),
                                        vehicle_type.to_owned(),
                                        &data.auth_api_key,
                                    )
                                    .await;
                                }
                            };
                        }
                    }
                    Some(RideStatus::INPROGRESS) => {
                        if let (Some(location), Some(ride_id)) =
                            (stop_detected.as_ref(), driver_ride_id.as_ref())
                        {
                            if distance_between_in_meters(&destination, &location)
                                < data.driver_reached_destination_buffer
                            {
                                let _ = driver_reached_destination(
                                    &data.driver_reached_destination_callback_url,
                                    &location,
                                    ride_id.to_owned(),
                                    driver_id.to_owned(),
                                    vehicle_type.to_owned(),
                                    &data.auth_api_key,
                                )
                                .await;
                            }
                        }
                    }
                    _ => {}
                }

                for (callback_url, violation) in violation_detection_requests {
                    if let Err(err) = trigger_detection_alert(
                        &callback_url,
                        violation,
                        detection_callback_api_key(&callback_url, &data),
                    )
                    .await
                    .map_err(|err| AppError::AlertRequestFailed(err.message()))
                    {
                        warn!("Violation Alert could not be sent. {} ", err);
                    }
                }
            }
            Some(RideInfo::Car {
                pickup_location: _,
                min_distance_between_two_points: _,
                ride_stops: _,
                is_manual_arrival: _,
                drop_location: _,
            }) => {
                if let (Some(location), Some(ride_id)) =
                    (stop_detected.as_ref(), driver_ride_id.as_ref())
                {
                    if let Some(stop_detection_config) = data.stop_detection.get(&base_vehicle_type)
                    {
                        let stop_detection_config = match driver_ride_status {
                            Some(RideStatus::NEW) => stop_detection_config.get(&RideStatus::NEW),
                            Some(RideStatus::INPROGRESS) => {
                                stop_detection_config.get(&RideStatus::INPROGRESS)
                            }
                            _ => None,
                        };
                        if let Some(config) = stop_detection_config {
                            let _ = trigger_stop_detection_event(
                                &config.stop_detection_update_callback_url,
                                location,
                                ride_id.to_owned(),
                                driver_id.to_owned(),
                                &data.auth_api_key,
                            )
                            .await;
                        }
                    }
                }

                if is_driver_ride_notification_status_changed {
                    if let (Some(status), Some(driver_ride_id)) =
                        (driver_ride_notification_status, driver_ride_id.clone())
                    {
                        let _ = trigger_fcm_bap(
                            &data.trigger_fcm_callback_url_bap,
                            driver_ride_id,
                            driver_id.clone(),
                            status,
                            &data.rider_auth_api_key,
                        )
                        .await
                        .map_err(|err| AppError::DriverSendingFCMFailed(err.message()));
                    }
                }

                for (callback_url, violation) in violation_detection_requests {
                    if let Err(err) = trigger_detection_alert(
                        &callback_url,
                        violation,
                        detection_callback_api_key(&callback_url, &data),
                    )
                    .await
                    .map_err(|err| AppError::AlertRequestFailed(err.message()))
                    {
                        warn!("Violation Alert could not be sent. {} ", err);
                    }
                }
            }
            None => {
                if let (Some(location), Some(ride_id)) =
                    (stop_detected.as_ref(), driver_ride_id.as_ref())
                {
                    if let Some(stop_detection_config) = data.stop_detection.get(&base_vehicle_type)
                    {
                        let stop_detection_config = match driver_ride_status {
                            Some(RideStatus::NEW) => stop_detection_config.get(&RideStatus::NEW),
                            Some(RideStatus::INPROGRESS) => {
                                stop_detection_config.get(&RideStatus::INPROGRESS)
                            }
                            _ => None,
                        };
                        if let Some(config) = stop_detection_config {
                            let _ = trigger_stop_detection_event(
                                &config.stop_detection_update_callback_url,
                                location,
                                ride_id.to_owned(),
                                driver_id.to_owned(),
                                &data.auth_api_key,
                            )
                            .await;
                        }
                    }
                }
            }
        }

        let next_upcoming_stop_eta = upcoming_stops_with_eta.and_then(|upcoming_stops_with_eta| {
            upcoming_stops_with_eta
                .iter()
                .find(|stop| stop.status == UpcomingStopStatus::Upcoming)
                .and_then(|upcoming_stop_with_eta| {
                    Some(TimeStamp(
                        upcoming_stop_with_eta.eta.inner()
                            + Duration::from_secs(upcoming_stop_with_eta.delta as u64),
                    ))
                })
        });

        kafka_stream_updates(
            &data.producer,
            &data.secondary_producer,
            &data.driver_location_update_topic,
            data.bucket_size,
            locations,
            current_ts,
            merchant_id,
            merchant_operating_city_id,
            driver_ride_id,
            driver_ride_status,
            driver_mode,
            &driver_id,
            vehicle_type,
            stop_detected,
            next_upcoming_stop_eta,
            // travelled_distance,
        )
        .await;
    });

    Ok(())
}

#[macros::measure_duration]
pub async fn track_driver_location(
    data: Data<AppState>,
    ride_id: RideId,
) -> Result<DriverLocationResponse, AppError> {
    let RideId(unwrapped_ride_id) = ride_id.to_owned();

    let driver_details = match get_driver_details(&data.redis, &ride_id).await? {
        Some(details) => details,
        None => {
            if let Some(ref secondary_redis) = data.secondary_redis {
                warn!(
                    tag = "[Track Driver Location]",
                    "driver_details not found in primary redis for ride_id: {}, trying secondary",
                    unwrapped_ride_id
                );
                get_driver_details(secondary_redis, &ride_id).await?.ok_or(
                    AppError::InvalidRideStatus(
                        unwrapped_ride_id.to_owned(),
                        "COMPLETED".to_string(),
                    ),
                )?
            } else {
                return Err(AppError::InvalidRideStatus(
                    unwrapped_ride_id.to_owned(),
                    "COMPLETED".to_string(),
                ));
            }
        }
    };

    let driver_location_details =
        match get_driver_location(&data.redis, &driver_details.driver_id).await? {
            Some(details) => details,
            None => {
                if let Some(ref secondary_redis) = data.secondary_redis {
                    warn!(
                    tag = "[Track Driver Location]",
                    "driver_location not found in primary redis for ride_id: {}, trying secondary",
                    unwrapped_ride_id
                );
                    get_driver_location(secondary_redis, &driver_details.driver_id)
                        .await?
                        .ok_or(AppError::DriverLastKnownLocationNotFound)?
                } else {
                    return Err(AppError::DriverLastKnownLocationNotFound);
                }
            }
        };

    let delay_time = match driver_location_details.ride_status {
        Some(RideStatus::NEW) => {
            Utc::now().timestamp() - data.driver_location_delay_for_new_ride_sec
        }
        _ => Utc::now().timestamp() - data.driver_location_delay_in_sec,
    };

    let TimeStamp(driver_update_time) =
        driver_location_details.driver_last_known_location.timestamp;
    if driver_update_time.timestamp() < delay_time {
        Arbiter::current().spawn(async move {
            let _ = trigger_fcm_dobpp(
                &data.trigger_fcm_callback_url,
                ride_id,
                driver_details.driver_id,
            )
            .await
            .map_err(|err| AppError::DriverSendingFCMFailed(err.message()));
        });
    }

    Ok(DriverLocationResponse {
        curr_point: driver_location_details.driver_last_known_location.location,
        last_update: driver_location_details.driver_last_known_location.timestamp,
    })
}

/// Generic: track person location by entity. Resolves person from entity, returns last location from person_detail.
pub async fn track_person_entity_location(
    data: Data<AppState>,
    person_type: PersonType,
    entity_type: &str,
    entity_id: &str,
) -> Result<PersonLocationResponse, AppError> {
    if person_type.is_bus_crew() {
        return Err(AppError::InvalidRequest(
            "bus crew (bus_conductor / bus_driver) is not tracked via entity location; \
             they forward directly to Kafka"
                .to_string(),
        ));
    }
    let person_id_str = get_person_by_entity(&data.redis, entity_type, entity_id)
        .await?
        .ok_or(AppError::RiderLocationNotFound)?;
    let person_id = PersonId(person_id_str);
    let details = get_person_detail(&data.redis, person_type, &person_id)
        .await?
        .ok_or(AppError::RiderLocationNotFound)?;
    Ok(PersonLocationResponse {
        curr_point: details.last_known_location.location,
        last_update: details.last_known_location.timestamp,
        accuracy: details.last_known_location.accuracy,
    })
}

/// Generic: update person location (batch). Rider-only for now; uses generic keys and entity_loc vector.
pub async fn update_person_location(
    person_type: PersonType,
    token: Token,
    data: Data<AppState>,
    locations: Vec<UpdatePersonLocationRequest>,
) -> Result<HttpResponse, AppError> {
    if locations.is_empty() {
        return Ok(HttpResponse::Ok().finish());
    }
    match person_type {
        PersonType::Rider => {
            let (person_id, merchant_id, _merchant_operating_city_id) =
                get_rider_id_from_authentication(
                    &data.redis,
                    &data.rider_auth_url,
                    &data.rider_auth_api_key,
                    &data.rider_auth_token_expiry,
                    &token,
                )
                .await?;
            let entity_details =
                get_entity_details_for_person(&data.redis, &merchant_id, person_type, &person_id)
                    .await?
                    .ok_or(AppError::InvalidRequest(
                        "No active entity for rider; call entity upsert start first".to_string(),
                    ))?;
            let current_ts = Utc::now();
            let mut locations = locations;
            locations.sort_by(|a, b| {
                let TimeStamp(a_ts) = a.ts;
                let TimeStamp(b_ts) = b.ts;
                a_ts.cmp(&b_ts)
            });
            let person_detail = get_person_detail(&data.redis, person_type, &person_id).await?;
            let locations: Vec<UpdatePersonLocationRequest> = locations
                .into_iter()
                .filter(|loc| {
                    person_detail
                        .as_ref()
                        .map(|d| loc.ts >= d.last_known_location.timestamp)
                        .unwrap_or(true)
                })
                .collect();
            let latest = match locations.last() {
                Some(l) => l.clone(),
                None => return Ok(HttpResponse::Ok().finish()),
            };
            info!(
                tag = "[Person Location Updates]",
                "Got location updates for Rider Id : {:?} (entity: {:?})",
                person_id.inner(),
                entity_details.entities
            );
            let city = get_city(&latest.pt.lat, &latest.pt.lon, &data.polygon)?;
            sliding_window_limiter(
                &data.redis,
                &person_rate_limit_key(&merchant_id, &person_id, &city),
                data.location_update_limit,
                data.location_update_interval as u32,
            )
            .await?;
            with_lock_redis(
                &data.redis,
                person_processing_lock_key(&merchant_id, person_type, &person_id, &city),
                60,
                process_person_locations,
                (
                    data.clone(),
                    locations,
                    TimeStamp(current_ts),
                    merchant_id,
                    person_type,
                    person_id.inner().clone(),
                ),
            )
            .await?;
            Ok(HttpResponse::Ok().finish())
        }
        PersonType::Driver => Err(AppError::InvalidRequest(
            "Generic update_person_location does not support driver; use existing driver API"
                .to_string(),
        )),
        PersonType::BusConductor | PersonType::BusDriver | PersonType::SharedCabDriver => {
            Err(AppError::InvalidRequest(
                "Generic update_person_location does not support bus crew; \
             use /ui/driver/location with person_type=bus_conductor or bus_driver"
                    .to_string(),
            ))
        }
    }
}

async fn process_person_locations(
    args: (
        Data<AppState>,
        Vec<UpdatePersonLocationRequest>,
        TimeStamp,
        MerchantId,
        PersonType,
        String,
    ),
) -> Result<(), AppError> {
    let (data, locations, _current_ts, merchant_id, person_type, person_id) = args;
    let person_id = PersonId(person_id);
    let last = match locations.last() {
        Some(l) => l,
        None => return Ok(()),
    };
    let person_detail = PersonAllDetails {
        last_known_location: PersonLastKnownLocation {
            location: last.pt.clone(),
            timestamp: last.ts,
            merchant_id: merchant_id.clone(),
            bear: last.bear,
            accuracy: last.acc,
        },
    };
    set_person_detail(
        &data.redis,
        person_type,
        &person_id,
        &person_detail,
        &data.redis_expiry,
    )
    .await?;

    // For each active entity, check if it has broadcasters that need location pings.
    let entity_map =
        get_entity_details_for_person(&data.redis, &merchant_id, person_type, &person_id).await?;
    if let Some(map) = entity_map {
        for (entity_type, entry) in &map.entities {
            for broadcaster_id in &entry.broadcaster_ids {
                if let Some(cfg) = entry
                    .broadcaster_configs
                    .iter()
                    .find(|c| c.broadcaster_id == *broadcaster_id)
                {
                    let redis_clone = data.redis.clone();
                    let broadcaster_id_owned = broadcaster_id.clone();
                    let cfg_owned = cfg.clone();
                    let lat = last.pt.lat.inner();
                    let lon = last.pt.lon.inner();
                    let redis_expiry = data.redis_expiry;
                    let merchant_id_clone = merchant_id.clone();
                    let person_id_clone = person_id.clone();
                    let entity_type_clone = entity_type.clone();
                    Arbiter::current().spawn(async move {
                        try_send_broadcast_trace(
                            redis_clone,
                            broadcaster_id_owned,
                            cfg_owned,
                            lat,
                            lon,
                            redis_expiry,
                            merchant_id_clone,
                            person_type,
                            person_id_clone,
                            entity_type_clone,
                        )
                        .await;
                    });
                }
            }
        }
    }

    Ok(())
}

/// Fire-and-forget: rate-limits via a Redis lock, refreshes the bearer token reactively on 401,
/// and POSTs a location trace via the appropriate ExternalLocationProvider.
async fn try_send_broadcast_trace(
    redis: std::sync::Arc<RedisConnectionPool>,
    broadcaster_id: String,
    mut cfg: BroadcastTraceConfig,
    lat: f64,
    lon: f64,
    redis_expiry: u32,
    merchant_id: MerchantId,
    person_type: PersonType,
    person_id: PersonId,
    entity_type: String,
) {
    let now_secs = chrono::Utc::now().timestamp();

    // Rate-limit: skip if we traced within the last polling_interval_secs.
    let should_trace = match cfg.last_trace_ts {
        None => true,
        Some(last_ts) => now_secs - last_ts >= cfg.polling_interval_secs as i64,
    };
    if !should_trace {
        return;
    }

    // time_diff_secs shifts the UTC epoch into city-local wall-clock time so the provider
    // receives a human-readable local datetime string in YYYY-MM-DD HH:MM:SS format.
    let local_ts = chrono::DateTime::from_timestamp(now_secs + cfg.time_diff_secs, 0)
        .unwrap_or_else(chrono::Utc::now);
    let datetime_str = local_ts.format("%Y-%m-%d %H:%M:%S").to_string();

    // Proactive token refresh: renew 60 seconds before expiry.
    // if cfg.token_expires_at <= now_secs + 60 {
    //     tracing::info!(
    //         "[broadcast trace] broadcaster_id={} | step: token expiring soon (expires_at={}, now={}), proactive refresh",
    //         broadcaster_id, cfg.token_expires_at, now_secs
    //     );
    //     match refresh_token(&redis, &broadcaster_id, &mut cfg, redis_expiry, now_secs).await {
    //         Ok(()) => {
    //             tracing::info!("[broadcast trace] broadcaster_id={} | step: proactive token refresh succeeded", broadcaster_id);
    //         }
    //         Err(()) => return,
    //     }
    // }

    let mut provider = match crate::outbound::provider::make_provider(&cfg) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(
                "Failed to build provider for broadcaster {}: {}",
                broadcaster_id,
                e
            );
            return;
        }
    };

    let trace_result = provider.send_ping(lat, lon, &datetime_str).await;

    let trace_result = match trace_result {
        Err(AppError::TraceTokenExpired) => {
            // Reactive token refresh: provider returned 401 — refresh and retry once.
            match refresh_token(
                &redis,
                &broadcaster_id,
                &mut cfg,
                redis_expiry,
                now_secs,
                &merchant_id,
                person_type,
                &person_id,
                &entity_type,
            )
            .await
            {
                Ok(()) => {
                    provider.update_token(cfg.access_token.clone(), cfg.token_expires_at);
                    provider.send_ping(lat, lon, &datetime_str).await
                }
                Err(()) => return,
            }
        }
        other => other,
    };

    match trace_result {
        Ok(()) => {
            cfg.last_trace_ts = Some(now_secs);
            if let Err(e) = persist_broadcaster_config(
                &redis,
                &merchant_id,
                person_type,
                &person_id,
                &entity_type,
                &broadcaster_id,
                &cfg,
                &redis_expiry,
            )
            .await
            {
                tracing::error!(
                    "Failed to update broadcast_trace_config after trace for {}: {}",
                    broadcaster_id,
                    e
                );
            }
        }
        Err(e) => {
            tracing::error!(
                "Broadcast trace failed for broadcaster {}: {}",
                broadcaster_id,
                e
            );
        }
    }
}

/// Persist updated BroadcastTraceConfig back into the entity_details map.
async fn persist_broadcaster_config(
    redis: &RedisConnectionPool,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    entity_type: &str,
    broadcaster_id: &str,
    cfg: &BroadcastTraceConfig,
    expiry: &u32,
) -> Result<(), AppError> {
    let mut map = get_entity_details_for_person(redis, merchant_id, person_type, person_id)
        .await?
        .unwrap_or_else(|| PersonEntityDetailsMap {
            entities: std::collections::HashMap::new(),
            merchant_id: merchant_id.clone(),
        });
    if let Some(entry) = map.entities.get_mut(entity_type) {
        if let Some(existing) = entry
            .broadcaster_configs
            .iter_mut()
            .find(|c| c.broadcaster_id == broadcaster_id)
        {
            *existing = cfg.clone();
        } else {
            let mut new_cfg = cfg.clone();
            new_cfg.broadcaster_id = broadcaster_id.to_string();
            entry.broadcaster_configs.push(new_cfg);
        }
    }
    set_entity_details_for_person(redis, merchant_id, person_type, person_id, &map, expiry).await
}

/// Refresh the external bearer token via reauth and persist the updated config.
/// Returns `Ok(())` on success, `Err(())` if the refresh failed (already logged).
async fn refresh_token(
    redis: &RedisConnectionPool,
    broadcaster_id: &str,
    cfg: &mut BroadcastTraceConfig,
    redis_expiry: u32,
    _now_secs: i64,
    merchant_id: &MerchantId,
    person_type: PersonType,
    person_id: &PersonId,
    entity_type: &str,
) -> Result<(), ()> {
    match crate::outbound::external::refresh_external_trace_token(
        &cfg.ny_reauth_url,
        &cfg.ny_api_key,
        &cfg.merchant_operating_city_id,
    )
    .await
    {
        Ok(resp) => {
            cfg.access_token = resp.access_token;
            cfg.token_expires_at = resp.expires_at;
            // Persist refreshed token so sibling workers pick it up.
            if let Err(e) = persist_broadcaster_config(
                redis,
                merchant_id,
                person_type,
                person_id,
                entity_type,
                broadcaster_id,
                cfg,
                &redis_expiry,
            )
            .await
            {
                tracing::error!(
                    "Failed to persist refreshed external token for {}: {}",
                    broadcaster_id,
                    e
                );
            }
            Ok(())
        }
        Err(e) => {
            tracing::error!(
                "External token refresh failed for broadcaster {}: {}",
                broadcaster_id,
                e
            );
            Err(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod bus_gps_update_tests {
    use super::*;

    fn payload(speed: Option<SpeedInKiloMeterPerHour>) -> serde_json::Value {
        serde_json::to_value(BusGpsUpdate {
            device_id: "kolkata_bus:WB01AB1234".to_string(),
            vehicle_no: "WB01AB1234".to_string(),
            person_type: "bus_conductor",
            gtfs_id: "kolkata_bus".to_string(),
            route_code: None,
            trip_id: None,
            driver_id: None,
            lat: 22.5726,
            lon: 88.3639,
            timestamp: 1_700_000_000,
            server_time: 1_700_000_001,
            provider: "lts-bus-conductor",
            speed,
        })
        .unwrap()
    }

    #[test]
    fn speed_is_forwarded_as_bare_kmph_number() {
        let speed = forwardable_speed_kmph(Some(SpeedInMeterPerSecond(12.5)));
        assert_eq!(payload(speed)["speed"], serde_json::json!(45.0));
    }

    #[test]
    fn a_shared_cab_with_no_run_is_forwarded_only_for_its_standby_plate_and_without_a_route() {
        let route = || Some("SC-1".to_string());
        let run = || Some("run-1".to_string());
        assert_eq!(
            shared_cab_trip_and_route(run(), None, "ML05A1", route()),
            Some((run(), route()))
        );
        assert_eq!(
            shared_cab_trip_and_route(None, Some("ML05A1"), "ML05A1", route()),
            Some((None, None))
        );
        assert_eq!(
            shared_cab_trip_and_route(None, Some("ML05B2"), "ML05A1", route()),
            None
        );
        assert_eq!(
            shared_cab_trip_and_route(None, None, "ML05A1", route()),
            None
        );
    }

    #[test]
    fn only_a_bus_ride_is_a_shared_cab_run() {
        let point = || Point {
            lat: Latitude(25.57),
            lon: Longitude(91.88),
        };
        let ride = |ride_info| RideDetails {
            ride_id: RideId("r1".to_string()),
            ride_status: RideStatus::INPROGRESS,
            ride_info,
            expected_end_ts: None,
        };
        assert!(is_shared_cab_run(&ride(Some(RideInfo::Bus {
            started_at: None,
            route_code: "SC-1".to_string(),
            route_long_name: None,
            bus_number: "ML05A1".to_string(),
            source: None,
            destination: point(),
            driver_name: None,
            group_id: None,
        }))));
        assert!(!is_shared_cab_run(&ride(Some(RideInfo::Car {
            pickup_location: point(),
            min_distance_between_two_points: None,
            ride_stops: None,
            is_manual_arrival: None,
            drop_location: None,
        }))));
        assert!(!is_shared_cab_run(&ride(None)));
    }

    #[test]
    fn the_standby_plate_is_that_of_an_online_shared_cab_on_no_ride() {
        let data = |active, on_ride, tier: &str| DriverPoolDataForSharedCab {
            active: Some(active),
            on_ride: Some(on_ride),
            selected_service_tiers: Some(vec![tier.to_string()]),
            registration_no: Some("ML05A1".to_string()),
        };
        assert_eq!(
            shared_cab_standby_plate(data(true, false, "SHARED_CAB")),
            Some("ML05A1".to_string())
        );
        assert_eq!(
            shared_cab_standby_plate(data(false, false, "SHARED_CAB")),
            None
        );
        assert_eq!(
            shared_cab_standby_plate(data(true, true, "SHARED_CAB")),
            None
        );
        assert_eq!(shared_cab_standby_plate(data(true, false, "SEDAN")), None);
    }

    #[test]
    fn absent_speed_omits_the_key() {
        assert!(payload(None).get("speed").is_none());
    }

    #[test]
    fn non_finite_speed_is_dropped() {
        for speed in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                forwardable_speed_kmph(Some(SpeedInMeterPerSecond(speed))),
                None
            );
        }
    }

    #[test]
    fn speed_overflowing_to_infinity_is_dropped() {
        assert!(f64::MAX.is_finite(), "precondition: input is finite");
        assert_eq!(
            forwardable_speed_kmph(Some(SpeedInMeterPerSecond(f64::MAX))),
            None
        );
    }

    #[test]
    fn finite_speed_converts_to_kmph() {
        for (mps, kmph) in [(0.0, 0.0), (1.0, 3.6), (12.5, 45.0), (-3.0, -10.8)] {
            assert_eq!(
                forwardable_speed_kmph(Some(SpeedInMeterPerSecond(mps))),
                Some(SpeedInKiloMeterPerHour(kmph)),
                "{mps} m/s"
            );
        }
        assert_eq!(forwardable_speed_kmph(None), None);
    }

    #[test]
    fn non_finite_is_reachable_through_the_string_deserializer() {
        for raw in ["\"NaN\"", "\"inf\"", "\"-inf\""] {
            let parsed = serde_json::from_str::<SpeedInMeterPerSecond>(raw).unwrap();
            assert!(!parsed.inner().is_finite(), "{raw} should parse non-finite");
            assert_eq!(forwardable_speed_kmph(Some(parsed)), None);
        }
    }

    #[test]
    fn wire_contract_is_complete() {
        let value = payload(Some(SpeedInKiloMeterPerHour(0.0)));
        let keys: std::collections::BTreeSet<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(|k| k.as_str())
            .collect();
        assert_eq!(
            keys,
            [
                "deviceId",
                "vehicleNo",
                "personType",
                "gtfsId",
                "lat",
                "long",
                "timestamp",
                "serverTime",
                "provider",
                "speed",
            ]
            .into_iter()
            .collect()
        );
    }
}

#[cfg(test)]
mod vehicle_trip_owner_tests {
    use super::*;

    fn resolved(online_waybill: bool, crew_badges: &[&str]) -> CachedTripOwner {
        CachedTripOwner::Resolved(VehicleTripOwner {
            online_waybill,
            crew_badges: crew_badges.iter().map(|badge| badge.to_string()).collect(),
        })
    }

    #[test]
    fn crew_badge_of_online_waybill_is_owner() {
        let check = check_owner(&resolved(true, &["D1", "C1"]), Some("C1"));
        assert_eq!(check, OwnerCheck::Owner);
    }

    #[test]
    fn badge_outside_the_crew_is_dropped() {
        let check = check_owner(&resolved(true, &["D1", "C1"]), Some("D9"));
        assert_eq!(check, OwnerCheck::NotOwner);
    }

    #[test]
    fn no_online_waybill_drops_even_former_crew() {
        assert_eq!(
            check_owner(&resolved(false, &[]), Some("D1")),
            OwnerCheck::NoOnlineWaybill
        );
        assert_eq!(
            check_owner(&resolved(false, &[]), None),
            OwnerCheck::NoOnlineWaybill
        );
    }

    #[test]
    fn missing_badge_on_online_waybill_is_forwarded() {
        assert_eq!(
            check_owner(&resolved(true, &["D1"]), None),
            OwnerCheck::NoBadge
        );
        assert_eq!(
            check_owner(&resolved(true, &["D1"]), Some("  ")),
            OwnerCheck::NoBadge
        );
    }

    #[test]
    fn badges_are_compared_trimmed() {
        assert_eq!(
            check_owner(&resolved(true, &[" D1 "]), Some("D1 ")),
            OwnerCheck::Owner
        );
    }

    #[test]
    fn unknown_is_forwarded() {
        assert_eq!(
            check_owner(&CachedTripOwner::Unknown, Some("D1")),
            OwnerCheck::Unknown
        );
    }

    #[test]
    fn only_owner_no_badge_and_unknown_are_forwarded() {
        assert!(OwnerCheck::Owner.allows_forward());
        assert!(OwnerCheck::NoBadge.allows_forward());
        assert!(OwnerCheck::Unknown.allows_forward());
        assert!(!OwnerCheck::NotOwner.allows_forward());
        assert!(!OwnerCheck::NoOnlineWaybill.allows_forward());
    }
}
