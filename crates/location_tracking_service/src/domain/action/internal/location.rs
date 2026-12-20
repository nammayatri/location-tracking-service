/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/
#![allow(clippy::all)]
use std::collections::HashMap;

use crate::tools::error::AppError;
use crate::{
    common::{
        kafka::enqueue_to_kafka,
        types::*,
        utils::{distance_between_in_meters, get_bucket_from_timestamp, get_city},
    },
    domain::{action::ui::location::BusGpsUpdate, types::internal::location::*},
    environment::AppState,
    kafka::{
        producers::kafka_stream_nearby_debug,
        types::{DriverNearbyDebugEntry, DriverNearbyDebugUpdate},
    },
    redis::commands::*,
    tools::prometheus::{MEASURE_DURATION, NEARBY_DRIVERS_RETURNED, QUEUE_EVICTIONS},
};
use actix_web::web::Data;
use chrono::Utc;
use geohash::{encode, Coord};
use shared::measure_latency_duration;
use shared::redis::types::RedisConnectionPool;
use shared::tools::logger::*;
use strum::IntoEnumIterator;

#[macros::measure_duration]
#[allow(clippy::too_many_arguments)]
async fn search_nearby_drivers_with_vehicle(
    redis: &RedisConnectionPool,
    nearby_bucket_threshold: &u64,
    merchant_id: &MerchantId,
    city: &CityName,
    vehicle: &VehicleType,
    bucket: &u64,
    location: Point,
    radius: &Radius,
    group_id: &Option<String>,
    group_id2: &Option<String>,
) -> Result<Vec<DriverLocationDetail>, AppError> {
    let nearby_drivers = get_drivers_within_radius(
        redis,
        nearby_bucket_threshold,
        merchant_id,
        city,
        vehicle,
        bucket,
        location,
        radius,
    )
    .await?;

    let driver_ids: Vec<DriverId> = nearby_drivers
        .iter()
        .map(|driver| driver.driver_id.to_owned())
        .collect();

    let driver_last_known_location = get_all_driver_last_locations(redis, &driver_ids).await?;

    let resp = if [VehicleType::BusAc, VehicleType::BusNonAc]
        .iter()
        .any(|vehicle_type| vehicle_type == vehicle)
    {
        let driver_ride_details =
            get_all_driver_ride_details(redis, &driver_ids, merchant_id).await?;

        let resp = nearby_drivers
            .iter()
            .zip(driver_last_known_location.iter())
            .zip(driver_ride_details.iter())
            .filter_map(
                |((driver, driver_last_known_location), driver_ride_detail)| {
                    if let (
                        Some(RideInfo::Bus {
                            group_id: Some(group_id),
                            ..
                        }),
                        Some(req_group_id),
                    ) = (
                        driver_ride_detail
                            .as_ref()
                            .map(|driver_ride_detail| driver_ride_detail.ride_info.to_owned())
                            .flatten(),
                        group_id.as_ref(),
                    ) {
                        if group_id == *req_group_id {
                            let (last_location_update_ts, bear, vehicle_type) =
                                driver_last_known_location
                                    .as_ref()
                                    .map(|driver_last_known_location| {
                                        (
                                            driver_last_known_location.timestamp,
                                            driver_last_known_location.bear,
                                            driver_last_known_location.vehicle_type,
                                        )
                                    })
                                    .unwrap_or((TimeStamp(Utc::now()), None, None));
                            Some(DriverLocationDetail {
                                driver_id: driver.driver_id.to_owned(),
                                lat: driver.location.lat,
                                lon: driver.location.lon,
                                coordinates_calculated_at: last_location_update_ts,
                                created_at: last_location_update_ts,
                                updated_at: last_location_update_ts,
                                merchant_id: merchant_id.to_owned(),
                                group_id: driver_last_known_location
                                    .as_ref()
                                    .and_then(|loc| loc.group_id.clone()),
                                group_id2: driver_last_known_location
                                    .as_ref()
                                    .and_then(|loc| loc.group_id2.clone()),
                                ride_details: driver_ride_detail.to_owned().map(|ride_detail| {
                                    RideDetailsApiEntity {
                                        ride_id: ride_detail.ride_id,
                                        ride_status: ride_detail.ride_status,
                                        ride_info: ride_detail.ride_info,
                                    }
                                }),
                                bear,
                                vehicle_type,
                            })
                        } else {
                            None
                        }
                    } else {
                        let (last_location_update_ts, bear, vehicle_type) =
                            driver_last_known_location
                                .as_ref()
                                .map(|driver_last_known_location| {
                                    (
                                        driver_last_known_location.timestamp,
                                        driver_last_known_location.bear,
                                        driver_last_known_location.vehicle_type,
                                    )
                                })
                                .unwrap_or((TimeStamp(Utc::now()), None, None));
                        Some(DriverLocationDetail {
                            driver_id: driver.driver_id.to_owned(),
                            lat: driver.location.lat,
                            lon: driver.location.lon,
                            coordinates_calculated_at: last_location_update_ts,
                            created_at: last_location_update_ts,
                            updated_at: last_location_update_ts,
                            merchant_id: merchant_id.to_owned(),
                            group_id: driver_last_known_location
                                .as_ref()
                                .and_then(|loc| loc.group_id.clone()),
                            group_id2: driver_last_known_location
                                .as_ref()
                                .and_then(|loc| loc.group_id2.clone()),
                            ride_details: driver_ride_detail.to_owned().map(|ride_detail| {
                                RideDetailsApiEntity {
                                    ride_id: ride_detail.ride_id,
                                    ride_status: ride_detail.ride_status,
                                    ride_info: ride_detail.ride_info,
                                }
                            }),
                            bear,
                            vehicle_type,
                        })
                    }
                },
            )
            .collect::<Vec<DriverLocationDetail>>();
        resp
    } else if [VehicleType::VipEscort, VehicleType::VipOfficer]
        .iter()
        .any(|vehicle_type| vehicle_type == vehicle)
    {
        let driver_ride_details =
            get_all_driver_ride_details(redis, &driver_ids, merchant_id).await?;

        let resp = nearby_drivers
            .iter()
            .zip(driver_last_known_location.iter())
            .zip(driver_ride_details.iter())
            .filter_map(
                |((driver, driver_last_known_location), driver_ride_detail)| {
                    if let (
                        Some(RideInfo::Pilot {
                            group_id: Some(group_id),
                            ..
                        }),
                        Some(req_group_id),
                    ) = (
                        driver_ride_detail
                            .as_ref()
                            .map(|driver_ride_detail| driver_ride_detail.ride_info.to_owned())
                            .flatten(),
                        group_id.as_ref(),
                    ) {
                        if group_id == *req_group_id {
                            let (last_location_update_ts, bear, vehicle_type) =
                                driver_last_known_location
                                    .as_ref()
                                    .map(|driver_last_known_location| {
                                        (
                                            driver_last_known_location.timestamp,
                                            driver_last_known_location.bear,
                                            driver_last_known_location.vehicle_type,
                                        )
                                    })
                                    .unwrap_or((TimeStamp(Utc::now()), None, None));
                            Some(DriverLocationDetail {
                                driver_id: driver.driver_id.to_owned(),
                                lat: driver.location.lat,
                                lon: driver.location.lon,
                                coordinates_calculated_at: last_location_update_ts,
                                created_at: last_location_update_ts,
                                updated_at: last_location_update_ts,
                                merchant_id: merchant_id.to_owned(),
                                group_id: driver_last_known_location
                                    .as_ref()
                                    .and_then(|loc| loc.group_id.clone()),
                                group_id2: driver_last_known_location
                                    .as_ref()
                                    .and_then(|loc| loc.group_id2.clone()),
                                ride_details: driver_ride_detail.to_owned().map(|ride_detail| {
                                    RideDetailsApiEntity {
                                        ride_id: ride_detail.ride_id,
                                        ride_status: ride_detail.ride_status,
                                        ride_info: ride_detail.ride_info,
                                    }
                                }),
                                bear,
                                vehicle_type,
                            })
                        } else {
                            None
                        }
                    } else {
                        let (last_location_update_ts, bear, vehicle_type) =
                            driver_last_known_location
                                .as_ref()
                                .map(|driver_last_known_location| {
                                    (
                                        driver_last_known_location.timestamp,
                                        driver_last_known_location.bear,
                                        driver_last_known_location.vehicle_type,
                                    )
                                })
                                .unwrap_or((TimeStamp(Utc::now()), None, None));
                        Some(DriverLocationDetail {
                            driver_id: driver.driver_id.to_owned(),
                            lat: driver.location.lat,
                            lon: driver.location.lon,
                            coordinates_calculated_at: last_location_update_ts,
                            created_at: last_location_update_ts,
                            updated_at: last_location_update_ts,
                            merchant_id: merchant_id.to_owned(),
                            group_id: driver_last_known_location
                                .as_ref()
                                .and_then(|loc| loc.group_id.clone()),
                            group_id2: driver_last_known_location
                                .as_ref()
                                .and_then(|loc| loc.group_id2.clone()),
                            ride_details: driver_ride_detail.to_owned().map(|ride_detail| {
                                RideDetailsApiEntity {
                                    ride_id: ride_detail.ride_id,
                                    ride_status: ride_detail.ride_status,
                                    ride_info: ride_detail.ride_info,
                                }
                            }),
                            bear,
                            vehicle_type,
                        })
                    }
                },
            )
            .collect::<Vec<DriverLocationDetail>>();
        resp
    } else {
        let make_detail =
            |driver: &DriverLocationPoint,
             driver_last_known_location: &Option<DriverLastKnownLocation>| {
                let (last_location_update_ts, bear, vehicle_type) = driver_last_known_location
                    .as_ref()
                    .map(|driver_last_known_location| {
                        (
                            driver_last_known_location.timestamp,
                            driver_last_known_location.bear,
                            driver_last_known_location.vehicle_type,
                        )
                    })
                    .unwrap_or((TimeStamp(Utc::now()), None, None));
                DriverLocationDetail {
                    driver_id: driver.driver_id.to_owned(),
                    lat: driver.location.lat,
                    lon: driver.location.lon,
                    coordinates_calculated_at: last_location_update_ts,
                    created_at: last_location_update_ts,
                    updated_at: last_location_update_ts,
                    merchant_id: merchant_id.to_owned(),
                    group_id: driver_last_known_location
                        .as_ref()
                        .and_then(|loc| loc.group_id.clone()),
                    group_id2: driver_last_known_location
                        .as_ref()
                        .and_then(|loc| loc.group_id2.clone()),
                    ride_details: None,
                    bear,
                    vehicle_type,
                }
            };

        let resp = nearby_drivers
            .iter()
            .zip(driver_last_known_location.iter())
            .filter_map(|(driver, driver_last_known_location)| {
                let mb_last_known_group_id = driver_last_known_location
                    .as_ref()
                    .and_then(|loc| loc.group_id.clone());

                let mb_last_known_group_id2 = driver_last_known_location
                    .as_ref()
                    .and_then(|loc| loc.group_id2.clone());

                match (
                    mb_last_known_group_id.as_ref(),
                    mb_last_known_group_id2.as_ref(),
                    group_id.as_ref(),
                    group_id2.as_ref(),
                ) {
                    // no filters by group_id (default)
                    (_, _, None, None) => Some(make_detail(driver, driver_last_known_location)),

                    // filter by group_id
                    (Some(last_known_group_id), _, Some(req_group_id), None)
                        if last_known_group_id == req_group_id =>
                    {
                        Some(make_detail(driver, driver_last_known_location))
                    }

                    // filter by group_id2
                    (_, Some(last_known_group_id2), None, Some(req_group_id2))
                        if last_known_group_id2 == req_group_id2 =>
                    {
                        Some(make_detail(driver, driver_last_known_location))
                    }

                    // filter by both group_id and group_id2
                    (
                        Some(last_known_group_id),
                        Some(last_known_group_id2),
                        Some(req_group_id),
                        Some(req_group_id2),
                    ) if last_known_group_id == req_group_id
                        && last_known_group_id2 == req_group_id2 =>
                    {
                        Some(make_detail(driver, driver_last_known_location))
                    }

                    _ => None,
                }
            })
            .collect::<Vec<DriverLocationDetail>>();
        resp
    };

    Ok(resp)
}

#[macros::measure_duration]
pub async fn get_nearby_drivers(
    data: Data<AppState>,
    NearbyDriversRequest {
        lat,
        lon,
        vehicle_type,
        radius,
        merchant_id,
        group_id,
        group_id2,
        search_try_id,
    }: NearbyDriversRequest,
) -> Result<NearbyDriverResponse, AppError> {
    let city = get_city(&lat, &lon, &data.polygon)?;

    let current_bucket = get_bucket_from_timestamp(&data.bucket_size, TimeStamp(Utc::now()));

    let resp = match vehicle_type {
        None => {
            let mut resp: Vec<DriverLocationDetail> = Vec::new();

            for vehicle in VehicleType::iter() {
                let nearby_drivers = search_nearby_drivers_with_vehicle(
                    &data.redis,
                    &data.nearby_bucket_threshold,
                    &merchant_id,
                    &city,
                    &vehicle,
                    &current_bucket,
                    Point { lat, lon },
                    &radius,
                    &group_id,
                    &group_id2,
                )
                .await;
                match nearby_drivers {
                    Ok(nearby_drivers) => {
                        maybe_emit_nearby_debug(
                            &data,
                            search_try_id.as_deref(),
                            &vehicle,
                            current_bucket,
                            lat,
                            lon,
                            &nearby_drivers,
                        );
                        resp.extend(nearby_drivers);
                    }
                    Err(err) => {
                        error!(tag="[Nearby Drivers For All Vehicle Types]", vehicle = %vehicle, "{:?}", err)
                    }
                }
            }

            resp
        }
        Some(vehicles) => {
            let mut resp: Vec<DriverLocationDetail> = Vec::new();
            for vehicle in vehicles {
                let nearby_drivers = search_nearby_drivers_with_vehicle(
                    &data.redis,
                    &data.nearby_bucket_threshold,
                    &merchant_id,
                    &city,
                    &vehicle,
                    &current_bucket,
                    Point { lat, lon },
                    &radius,
                    &group_id,
                    &group_id2,
                )
                .await;
                match nearby_drivers {
                    Ok(nearby_drivers) => {
                        maybe_emit_nearby_debug(
                            &data,
                            search_try_id.as_deref(),
                            &vehicle,
                            current_bucket,
                            lat,
                            lon,
                            &nearby_drivers,
                        );
                        resp.extend(nearby_drivers);
                    }
                    Err(err) => {
                        error!(tag="[Nearby Drivers For Specific Vehicle Types]", vehicle = %vehicle, "{:?}", err)
                    }
                }
            }
            resp
        }
    };

    NEARBY_DRIVERS_RETURNED.observe(resp.len() as f64);

    Ok(resp)
}

fn maybe_emit_nearby_debug(
    data: &Data<AppState>,
    search_try_id: Option<&str>,
    vehicle: &VehicleType,
    current_bucket: u64,
    lat: Latitude,
    lon: Longitude,
    matched_drivers: &[DriverLocationDetail],
) {
    let Some(search_try_id) = search_try_id else {
        return;
    };
    let Some(topic) = data.driver_nearby_debug_topic.clone() else {
        return;
    };
    if matched_drivers.is_empty() {
        return;
    }
    let producer = data.producer.clone();
    let secondary_producer = data.secondary_producer.clone();
    let buckets: Vec<u64> = (0..data.nearby_bucket_threshold)
        .map(|i| current_bucket - i)
        .collect();
    let drivers: Vec<DriverNearbyDebugEntry> = matched_drivers
        .iter()
        .map(|d| DriverNearbyDebugEntry {
            driver_id: d.driver_id.to_owned(),
            driver_lat: d.lat,
            driver_lon: d.lon,
        })
        .collect();
    let event = DriverNearbyDebugUpdate {
        search_try_id: search_try_id.to_owned(),
        vehicle_variant: vehicle.to_owned(),
        buckets,
        origin_lat: lat,
        origin_lon: lon,
        drivers,
    };

    tokio::spawn(async move {
        kafka_stream_nearby_debug(&producer, &secondary_producer, &topic, event).await;
    });
}

/// Searches the dedicated per-tag GEO buckets for an ops-assigned cohort tag
/// (e.g. "MAHILA_SHAKTI"), independent of vehicle_type. Backs the
/// driver-app backend's `nearByTagCount` estimate-visibility check, which
/// only consumes the response length -- per-driver enrichment (last-known
/// timestamp, bearing, vehicle_type, group) isn't needed at that stage, so
/// it's defaulted here instead of an extra per-driver Redis lookup.
#[macros::measure_duration]
pub async fn get_nearby_drivers_by_tag(
    data: Data<AppState>,
    NearbyDriversByTagRequest {
        lat,
        lon,
        tag,
        radius,
        merchant_id,
    }: NearbyDriversByTagRequest,
) -> Result<NearbyDriverResponse, AppError> {
    let city = get_city(&lat, &lon, &data.polygon)?;
    let current_bucket = get_bucket_from_timestamp(&data.bucket_size, TimeStamp(Utc::now()));

    let nearby_drivers = get_drivers_within_tag_radius(
        &data.redis,
        data.secondary_redis.as_deref(),
        &data.nearby_bucket_threshold,
        &merchant_id,
        &city,
        &tag,
        &current_bucket,
        Point { lat, lon },
        &radius,
    )
    .await?;

    let now = TimeStamp(Utc::now());
    let resp = nearby_drivers
        .iter()
        .map(|driver| DriverLocationDetail {
            driver_id: driver.driver_id.to_owned(),
            lat: driver.location.lat,
            lon: driver.location.lon,
            coordinates_calculated_at: now,
            created_at: now,
            updated_at: now,
            merchant_id: merchant_id.to_owned(),
            group_id: None,
            group_id2: None,
            ride_details: None,
            bear: None,
            vehicle_type: None,
        })
        .collect::<Vec<DriverLocationDetail>>();

    NEARBY_DRIVERS_RETURNED.observe(resp.len() as f64);

    Ok(resp)
}

#[macros::measure_duration]
pub async fn get_drivers_location(
    data: Data<AppState>,
    driver_ids: Vec<DriverId>,
) -> Result<Vec<DriverLocationDetail>, AppError> {
    let mut driver_locations = Vec::with_capacity(driver_ids.len());

    let driver_last_known_location =
        get_all_driver_last_locations(&data.redis, &driver_ids).await?;

    for (driver_id, driver_last_known_location) in
        driver_ids.iter().zip(driver_last_known_location.iter())
    {
        if let Some(driver_last_known_location) = driver_last_known_location {
            let driver_location = DriverLocationDetail {
                driver_id: driver_id.to_owned(),
                lat: driver_last_known_location.location.lat,
                lon: driver_last_known_location.location.lon,
                coordinates_calculated_at: driver_last_known_location.timestamp,
                created_at: driver_last_known_location.timestamp,
                updated_at: driver_last_known_location.timestamp,
                merchant_id: driver_last_known_location.merchant_id.to_owned(),
                group_id: driver_last_known_location.group_id.clone(),
                group_id2: driver_last_known_location.group_id2.clone(),
                ride_details: None,
                bear: driver_last_known_location.bear,
                vehicle_type: driver_last_known_location.vehicle_type.clone(),
            };
            driver_locations.push(driver_location);
        } else {
            warn!(
                "Driver last known location not found for DriverId : {:?}",
                driver_id
            );
        }
    }

    Ok(driver_locations)
}

pub async fn driver_block_till(
    data: Data<AppState>,
    request_body: DriverBlockTillRequest,
) -> Result<APISuccess, AppError> {
    let driver_details = get_driver_location(&data.redis, &request_body.driver_id).await?;

    if let Some(details) = driver_details {
        set_driver_last_location_update(
            &data.redis,
            &data.last_location_timstamp_expiry,
            &request_body.driver_id,
            &request_body.merchant_id,
            &details.driver_last_known_location.location,
            &details.driver_last_known_location.timestamp,
            &Some(request_body.block_till),
            details.stop_detection,
            &None::<RideStatus>,
            &None,
            &details.detection_state,
            &details.anti_detection_state,
            &details.violation_trigger_flag,
            &details.driver_pickup_distance,
            &details.driver_last_known_location.bear,
            &details.driver_last_known_location.vehicle_type,
            &details.driver_last_known_location.group_id,
            &details.driver_last_known_location.group_id2,
        )
        .await?;
    };
    Ok(APISuccess::default())
}

/// Floor for the last-forward record TTL so the speed check still sees a vehicle
/// that paused reporting for a few minutes; the record still ages out after that.
const CROWDSOURCED_LAST_FORWARD_MIN_TTL_SECS: u32 = 600;

/// Caller is rider-app's backend, authenticated via a static `crowdsourced_api_key` rather
/// than a driver token -- there's no per-rider session to check (no owner_check either;
/// that's rider-app's own boarding verification). Reuses the `bus_conductor` path's
/// `gtfs_id_to_topic` map and `BusGpsUpdate` shape.
pub async fn forward_crowdsourced_bus_location(
    data: Data<AppState>,
    api_key: Option<String>,
    req: CrowdsourcedBusLocationReq,
) -> Result<APISuccess, AppError> {
    let provided_api_key = api_key.ok_or(AppError::MissingApiKey)?;
    if provided_api_key != data.crowdsourced_api_key {
        return Err(AppError::InvalidApiKey);
    }

    let topic = data
        .gtfs_id_to_topic
        .get(&req.gtfs_id)
        .cloned()
        .ok_or_else(|| {
            AppError::InvalidRequest(format!(
                "no kafka topic configured for gtfs_id={}",
                req.gtfs_id
            ))
        })?;

    get_city(&Latitude(req.lat), &Longitude(req.lon), &data.polygon)?;

    let now = Utc::now().timestamp();
    let timestamp_skew = (now as i128 - req.timestamp as i128).abs();
    if timestamp_skew > data.crowdsourced_max_timestamp_skew_secs as i128 {
        return Err(AppError::InvalidGPSData(format!(
            "client timestamp too far from server time: skew={timestamp_skew}s"
        )));
    }

    let geohash = encode(
        Coord {
            x: req.lon,
            y: req.lat,
        },
        data.crowdsourced_geohash_precision,
    )
    .map_err(|err| AppError::InvalidGPSData(err.to_string()))?;

    let min_interval_secs = data.crowdsourced_min_forward_interval_secs;

    let last_forward =
        get_crowdsourced_last_forward(&data.redis, &req.gtfs_id, &req.vehicle_no).await?;

    if let Some(last) = &last_forward {
        let elapsed_secs = (now - last.forwarded_at).max(1) as f64;
        let distance_m = distance_between_in_meters(
            &Point {
                lat: Latitude(last.lat),
                lon: Longitude(last.lon),
            },
            &Point {
                lat: Latitude(req.lat),
                lon: Longitude(req.lon),
            },
        );
        let implied_speed_kmph = (distance_m / 1000.0) / (elapsed_secs / 3600.0);
        if implied_speed_kmph > data.crowdsourced_max_speed_kmph {
            return Err(AppError::InvalidGPSData(format!(
                "implausible speed for vehicle {}: {implied_speed_kmph:.1} km/h over {elapsed_secs:.0}s",
                req.vehicle_no
            )));
        }
    }

    let should_forward = match &last_forward {
        Some(last) => {
            last.geohash != geohash || now - last.forwarded_at >= min_interval_secs as i64
        }
        None => true,
    };

    if !should_forward {
        debug!(
            tag = "[Crowdsourced Ping Deduped]",
            gtfs_id = req.gtfs_id.as_str(),
            vehicle_no = req.vehicle_no.as_str(),
            "same geohash cell within min interval, skipping forward"
        );
        return Ok(APISuccess::default());
    }

    set_crowdsourced_last_forward(
        &data.redis,
        &req.gtfs_id,
        &req.vehicle_no,
        CrowdsourcedLastForward {
            geohash,
            forwarded_at: now,
            lat: req.lat,
            lon: req.lon,
        },
        min_interval_secs
            .saturating_mul(2)
            .max(CROWDSOURCED_LAST_FORWARD_MIN_TTL_SECS),
    )
    .await?;

    let payload = BusGpsUpdate {
        device_id: format!("crowdsourced:{}:{}", req.gtfs_id, req.vehicle_no),
        vehicle_no: req.vehicle_no.clone(),
        person_type: "rider_crowdsourced",
        gtfs_id: req.gtfs_id.clone(),
        route_code: req.route_code,
        trip_id: req.trip_id,
        driver_id: None,
        lat: req.lat,
        lon: req.lon,
        timestamp: req.timestamp,
        server_time: now,
        provider: "lts-rider-crowdsourced",
        speed: None,
    };

    enqueue_to_kafka(
        &data.enqueue_producer,
        &data.enqueue_secondary_producer,
        &topic,
        &req.vehicle_no,
        &payload,
    );

    Ok(APISuccess::default())
}

#[macros::measure_duration]
pub async fn track_vehicles(
    data: Data<AppState>,
    request_body: TrackVehicleRequest,
) -> Result<Vec<TrackVehicleResponse>, AppError> {
    let track_vehicle_info = match request_body {
        TrackVehicleRequest::RouteCode(route_code) => {
            get_route_location(&data.redis, &route_code).await?
        }
        TrackVehicleRequest::TripCodes(trip_codes) => {
            let mut track_vehicles_info = HashMap::new();
            for trip_code in trip_codes {
                let location = get_trip_location(&data.redis, &trip_code).await?;
                for (vehicle_number, vehicle_info) in location.into_iter() {
                    track_vehicles_info.insert(vehicle_number, vehicle_info);
                }
            }
            track_vehicles_info
        }
    };

    Ok(track_vehicle_info
        .into_iter()
        .map(|(vehicle_number, vehicle_info)| TrackVehicleResponse {
            vehicle_number,
            vehicle_info,
        })
        .collect())
}

pub async fn driver_queue_position(
    data: Data<AppState>,
    special_location_id: String,
    vehicle_type: String,
    driver_id: String,
) -> Result<DriverQueuePositionResponse, AppError> {
    let primary_redis = data.queue_redis();
    let (rank, queue_size) = get_driver_queue_position_and_size(
        &primary_redis,
        &special_location_id,
        &vehicle_type,
        &driver_id,
    )
    .await?;
    let offset = data.queue_position_range_offset;
    let queue_position_range = rank.map(|r| {
        let pos = r + 1; // 1-indexed
        let low = if pos <= offset { 1 } else { pos - offset };
        let high = std::cmp::min(pos + offset, queue_size);
        (low, high)
    });
    Ok(DriverQueuePositionResponse {
        queue_position_range,
        queue_size,
    })
}

pub async fn driver_queue_history(
    data: Data<AppState>,
    merchant_id: String,
    driver_id: String,
) -> Result<DriverQueueHistoryResponse, AppError> {
    let primary_redis = data.queue_redis();
    // Tracking state and event timeline can be fetched in parallel — neither
    // depends on the other.
    let (tracking, events) = tokio::try_join!(
        get_driver_queue_tracking(&primary_redis, &merchant_id, &driver_id),
        get_driver_queue_rank_history(&primary_redis, &merchant_id, &driver_id),
    )?;

    // Live ZRANK is only meaningful when we know which queue the driver is in.
    // If tracking is gone (driver was evicted), skip the lookup; the events
    // already tell the story of how they left.
    let current_rank = if let Some(ref t) = tracking {
        get_driver_queue_position(
            &primary_redis,
            &t.special_location_id,
            &t.vehicle_type,
            &driver_id,
        )
        .await?
    } else {
        None
    };

    Ok(DriverQueueHistoryResponse {
        tracking_state: tracking.map(|t| DriverQueueTrackingSnapshot {
            special_location_id: t.special_location_id,
            vehicle_type: t.vehicle_type,
            consecutive_exit_pings: t.consecutive_exit_pings,
            last_recorded_rank: t.last_recorded_rank,
        }),
        current_rank,
        events: events
            .into_iter()
            .map(|(timestamp, value)| DriverQueueHistoryEvent { timestamp, value })
            .collect(),
    })
}

pub async fn manual_queue_remove(
    data: Data<AppState>,
    special_location_id: String,
    vehicle_type: String,
    merchant_id: String,
    driver_id: String,
    reason: Option<String>,
) -> Result<APISuccess, AppError> {
    let primary_redis = data.queue_redis();
    remove_driver_from_queue(
        &primary_redis,
        &special_location_id,
        &vehicle_type,
        &driver_id,
    )
    .await?;
    delete_driver_queue_tracking(&primary_redis, &merchant_id, &driver_id).await?;
    // Normalize once: empty/whitespace-only reasons collapse to None so the
    // rank-history event and the prometheus label stay in sync.
    let normalized_reason = reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    // Append the manual eviction to the rank-history hash so the timeline
    // shows why the driver disappeared. Best-effort: rank history is
    // observability, not source-of-truth, so a failure here shouldn't fail
    // the API call.
    let event = match normalized_reason {
        Some(r) => format!("exit:manual:{}", r),
        None => "exit:manual".to_string(),
    };
    if let Err(err) = append_rank_history_event(
        &primary_redis,
        &merchant_id,
        &driver_id,
        Utc::now().timestamp() as f64,
        &event,
    )
    .await
    {
        error!(tag = "[Manual Queue Remove Rank History]", error = %err);
    }
    QUEUE_EVICTIONS
        .with_label_values(&[
            "manual",
            &special_location_id,
            normalized_reason.unwrap_or(""),
        ])
        .inc();
    Ok(APISuccess::default())
}

pub async fn manual_queue_add(
    data: Data<AppState>,
    special_location_id: String,
    vehicle_type: String,
    merchant_id: String,
    driver_id: String,
    queue_position: u64, // 1-indexed
) -> Result<APISuccess, AppError> {
    let primary_redis = data.queue_redis();
    // First remove the driver if already in a different queue
    let existing_tracking =
        get_driver_queue_tracking(&primary_redis, &merchant_id, &driver_id).await?;
    if let Some(old) = &existing_tracking {
        if old.special_location_id != special_location_id || old.vehicle_type != vehicle_type {
            remove_driver_from_queue(
                &primary_redis,
                &old.special_location_id,
                &old.vehicle_type,
                &driver_id,
            )
            .await?;
        }
    }

    // Also remove from the target queue if already present (to re-insert at new position)
    remove_driver_from_queue(
        &primary_redis,
        &special_location_id,
        &vehicle_type,
        &driver_id,
    )
    .await?;

    // Recompute queue size after removal
    let queue_size_after_removal =
        get_queue_size(&primary_redis, &special_location_id, &vehicle_type).await?;

    // Compute the score for the desired position
    let target_rank = if queue_position == 0 {
        0u64
    } else {
        (queue_position - 1).min(queue_size_after_removal)
    };

    let score = if queue_size_after_removal == 0 {
        // Empty queue — use current timestamp
        Utc::now().timestamp() as f64
    } else if target_rank == 0 {
        // Insert at the front — use score slightly before the first member
        let scores =
            get_queue_scores_at_range(&primary_redis, &special_location_id, &vehicle_type, 0, 0)
                .await?;
        if let Some((_, first_score)) = scores.first() {
            first_score - 1.0
        } else {
            Utc::now().timestamp() as f64
        }
    } else if target_rank >= queue_size_after_removal {
        // Insert at the end — use score slightly after the last member
        let last = queue_size_after_removal as i64 - 1;
        let scores = get_queue_scores_at_range(
            &primary_redis,
            &special_location_id,
            &vehicle_type,
            last,
            last,
        )
        .await?;
        if let Some((_, last_score)) = scores.first() {
            last_score + 1.0
        } else {
            Utc::now().timestamp() as f64
        }
    } else {
        // Insert between ranks (target_rank - 1) and target_rank
        let before = target_rank as i64 - 1;
        let at = target_rank as i64;
        let scores = get_queue_scores_at_range(
            &primary_redis,
            &special_location_id,
            &vehicle_type,
            before,
            at,
        )
        .await?;
        if scores.len() == 2 {
            (scores[0].1 + scores[1].1) / 2.0
        } else {
            Utc::now().timestamp() as f64
        }
    };

    add_driver_to_queue_force(
        &primary_redis,
        &special_location_id,
        &vehicle_type,
        &driver_id,
        score,
        data.queue_expiry_seconds as i64,
    )
    .await?;

    // Set tracking key
    set_driver_queue_tracking(
        &primary_redis,
        &merchant_id,
        &driver_id,
        &DriverQueueTracking {
            special_location_id,
            vehicle_type,
            consecutive_exit_pings: 0,
            // Manual insert doesn't know the post-insert ZRANK; let the
            // next drainer Enter for this driver record it fresh.
            last_recorded_rank: None,
        },
    )
    .await?;

    Ok(APISuccess::default())
}

pub async fn get_queue_drivers(
    data: Data<AppState>,
    special_location_id: String,
    vehicle_type: String,
) -> Result<QueueDriversResponse, AppError> {
    let primary_redis = data.queue_redis();
    let scores =
        get_queue_scores_at_range(&primary_redis, &special_location_id, &vehicle_type, 0, -1)
            .await?;
    let drivers = scores
        .into_iter()
        .enumerate()
        .filter_map(|(idx, (member, score))| {
            serde_json::from_str::<String>(&member)
                .ok()
                .map(|id| QueueDriverEntry {
                    driver_id: DriverId(id),
                    queue_position: (idx as u64) + 1,
                    queue_entry_time: chrono::DateTime::<chrono::Utc>::from_timestamp(
                        score as i64,
                        0,
                    ),
                })
        })
        .collect::<Vec<_>>();
    let queue_size = drivers.len() as u64;
    Ok(QueueDriversResponse {
        drivers,
        queue_size,
    })
}

pub async fn get_special_location_drivers(
    data: Data<AppState>,
    special_location_id: String,
) -> Result<SpecialLocationDriversResponse, AppError> {
    if !data.enable_special_location_bucketing {
        return Ok(SpecialLocationDriversResponse { driver_ids: vec![] });
    }
    let primary_redis = data.queue_redis();
    let current_bucket = get_bucket_from_timestamp(&data.bucket_size, TimeStamp(Utc::now()));
    let driver_ids = get_drivers_in_special_location(
        &primary_redis,
        &special_location_id,
        &current_bucket,
        &data.nearby_bucket_threshold,
    )
    .await?;
    Ok(SpecialLocationDriversResponse { driver_ids })
}
