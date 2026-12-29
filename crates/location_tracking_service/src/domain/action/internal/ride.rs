/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/

use crate::domain::types::ui::location::PersonType;
use crate::environment::AppState;
use crate::outbound::types::LocationUpdate;
use crate::redis::commands::*;
use crate::tools::error::AppError;
use crate::{common::types::*, domain::types::internal::ride::*};
use actix_web::web::Data;
use chrono::Utc;
use std::str::FromStr;

pub async fn ride_create(
    ride_id: RideId,
    data: Data<AppState>,
    request_body: RideCreateRequest,
) -> Result<APISuccess, AppError> {
    if let Some(false) | None = request_body.is_future_ride {
        set_ride_details_for_driver(
            &data.redis,
            &data.redis_expiry,
            &request_body.merchant_id,
            &request_body.driver_id,
            ride_id.to_owned(),
            RideStatus::NEW,
            request_body.ride_info,
            None,
        )
        .await?;
    }

    let driver_details = DriverDetails {
        driver_id: request_body.driver_id,
    };

    set_on_ride_driver_details(&data.redis, &data.redis_expiry, &ride_id, driver_details).await?;

    Ok(APISuccess::default())
}

pub async fn ride_start(
    ride_id: RideId,
    data: Data<AppState>,
    request_body: RideStartRequest,
) -> Result<APISuccess, AppError> {
    // The backend also calls this mid-ride when a booking is edited, and that must keep the waiting locations.
    let is_already_started = matches!(
        get_ride_details(&data.redis, &request_body.driver_id, &request_body.merchant_id).await,
        Ok(Some(details)) if details.ride_id == ride_id && details.ride_status == RideStatus::INPROGRESS
    );
    if !is_already_started {
        delete_on_ride_driver_locations(
            &data.redis,
            &request_body.driver_id,
            &request_body.merchant_id,
        )
        .await?;
    }

    let ride_expiry = ride_key_ttl(
        Utc::now().timestamp(),
        request_body.expected_end_ts,
        data.redis_expiry,
    );

    // Written only at assignment otherwise, so it could expire during a long trip.
    if request_body.expected_end_ts.is_some() {
        set_on_ride_driver_details(
            &data.redis,
            &ride_expiry,
            &ride_id,
            DriverDetails {
                driver_id: request_body.driver_id.to_owned(),
            },
        )
        .await?;
    }

    set_ride_details_for_driver(
        &data.redis,
        &ride_expiry,
        &request_body.merchant_id,
        &request_body.driver_id,
        ride_id,
        RideStatus::INPROGRESS,
        request_body.ride_info,
        request_body.expected_end_ts,
    )
    .await?;

    Ok(APISuccess::default())
}

pub async fn ride_end(
    ride_id: RideId,
    data: Data<AppState>,
    request_body: RideEndRequest,
) -> Result<RideEndResponse, AppError> {
    let mut on_ride_driver_locations = get_on_ride_driver_locations(
        &data.redis,
        &request_body.driver_id,
        &request_body.merchant_id,
        data.batch_size,
    )
    .await?;

    on_ride_driver_locations.push(LocationUpdate {
        lat: request_body.lat,
        lon: request_body.lon,
        ts: Some(request_body.ts.unwrap_or_else(|| Utc::now().timestamp())),
        acc: Some(Accuracy(0.0_f64)),
    });

    let cleaned_driver_ride = ride_cleanup(
        &data.redis,
        &request_body.merchant_id,
        &request_body.driver_id,
        &ride_id,
        &request_body.ride_info,
    )
    .await?;

    if let (true, Some(next_ride_id)) = (cleaned_driver_ride, request_body.next_ride_id) {
        let ride_details_request = RideDetailsRequest {
            ride_id: next_ride_id,
            ride_status: RideStatus::NEW,
            is_future_ride: Some(false),
            merchant_id: request_body.merchant_id,
            driver_id: request_body.driver_id.clone(),
            lat: request_body.lat,
            lon: request_body.lon,
            ride_info: None,
        };
        ride_details(data, ride_details_request).await?;
    }

    Ok(RideEndResponse {
        ride_id,
        driver_id: request_body.driver_id,
        loc: on_ride_driver_locations,
    })
}

pub async fn get_driver_locations(
    _ride_id: RideId,
    data: Data<AppState>,
    request_body: DriverLocationRequest,
) -> Result<DriverLocationResponse, AppError> {
    let on_ride_driver_locations = get_on_ride_driver_locations(
        &data.redis,
        &request_body.driver_id,
        &request_body.merchant_id,
        data.batch_size,
    )
    .await?;

    let driver_location_details = get_driver_location(&data.redis, &request_body.driver_id).await?;

    Ok(DriverLocationResponse {
        loc: on_ride_driver_locations,
        timestamp: driver_location_details.map(|driver_location_details| {
            driver_location_details.driver_last_known_location.timestamp
        }),
    })
}

pub async fn get_pickup_driver_locations(
    _ride_id: RideId,
    data: Data<AppState>,
    request_body: DriverLocationRequest,
) -> Result<DriverLocationResponse, AppError> {
    let on_pickup_driver_locations = get_on_pickup_driver_locations(
        &data.redis,
        &request_body.driver_id,
        &request_body.merchant_id,
        data.batch_size,
    )
    .await?;

    let driver_location_details = get_driver_location(&data.redis, &request_body.driver_id).await?;

    Ok(DriverLocationResponse {
        loc: on_pickup_driver_locations,
        timestamp: driver_location_details.map(|driver_location_details| {
            driver_location_details.driver_last_known_location.timestamp
        }),
    })
}

pub async fn ride_details(
    data: Data<AppState>,
    request_body: RideDetailsRequest,
) -> Result<APISuccess, AppError> {
    let driver_id = request_body.driver_id.clone();

    if let RideStatus::CANCELLED = request_body.ride_status {
        let _ = ride_cleanup(
            &data.redis,
            &request_body.merchant_id,
            &driver_id,
            &request_body.ride_id,
            &request_body.ride_info,
        )
        .await?;

        if let Some(driver_location) = get_driver_location(&data.redis, &driver_id).await? {
            set_driver_last_location_update(
                &data.redis,
                &data.redis_expiry,
                &driver_id,
                &request_body.merchant_id,
                &driver_location.driver_last_known_location.location,
                &driver_location.driver_last_known_location.timestamp,
                &driver_location.blocked_till,
                driver_location.stop_detection,
                &driver_location.ride_status,
                &None,
                &driver_location.detection_state,
                &driver_location.anti_detection_state,
                &driver_location.violation_trigger_flag,
                &driver_location.driver_pickup_distance,
                &driver_location.driver_last_known_location.bear,
                &driver_location.driver_last_known_location.vehicle_type,
                &driver_location.driver_last_known_location.group_id,
                &driver_location.driver_last_known_location.group_id2,
            )
            .await?;
        }
    } else {
        let driver_details = DriverDetails {
            driver_id: driver_id.clone(),
        };

        set_on_ride_driver_details(
            &data.redis,
            &data.redis_expiry,
            &request_body.ride_id,
            driver_details,
        )
        .await?;

        if let Some(false) | None = request_body.is_future_ride {
            set_ride_details_for_driver(
                &data.redis,
                &data.redis_expiry,
                &request_body.merchant_id,
                &driver_id,
                request_body.ride_id.to_owned(),
                request_body.ride_status,
                request_body.ride_info,
                None,
            )
            .await?;

            if let Some(driver_location) = get_driver_location(&data.redis, &driver_id).await? {
                set_driver_last_location_update(
                    &data.redis,
                    &data.redis_expiry,
                    &driver_id,
                    &request_body.merchant_id,
                    &driver_location.driver_last_known_location.location,
                    &driver_location.driver_last_known_location.timestamp,
                    &driver_location.blocked_till,
                    driver_location.stop_detection,
                    &driver_location.ride_status,
                    &Some(RideNotificationStatus::Idle),
                    &None,
                    &None,
                    &None,
                    &None,
                    &driver_location.driver_last_known_location.bear,
                    &driver_location.driver_last_known_location.vehicle_type,
                    &driver_location.driver_last_known_location.group_id,
                    &driver_location.driver_last_known_location.group_id2,
                )
                .await?;
            }
        }
    }

    Ok(APISuccess::default())
}

/// Build a BroadcastTraceConfig from the incoming request.
fn build_broadcaster_config(
    broadcaster_id: String,
    req: BroadcasterConfigRequest,
) -> BroadcastTraceConfig {
    BroadcastTraceConfig {
        broadcaster_id,
        external_reference_id: req.external_reference_id,
        base_url: req.base_url,
        access_token: req.access_token,
        token_expires_at: req.token_expires_at,
        ny_reauth_url: req.ny_reauth_url,
        ny_api_key: req.ny_api_key,
        merchant_operating_city_id: req.merchant_operating_city_id,
        polling_interval_secs: req.polling_interval_secs,
        time_diff_secs: req.time_diff_secs,
        last_trace_ts: None,
        expires_at: req.expires_at,
        provider: req.provider,
    }
}

/// Generic entity upsert: create (ride only), start, or end. Uses generic Redis keys; rider-only for now.
pub async fn entity_upsert(
    person_type: &str,
    entity_type: &str,
    entity_id_str: &str,
    data: Data<AppState>,
    request_body: EntityUpsertRequest,
) -> Result<EntityUpsertResponse, AppError> {
    let entity_id = match entity_type.to_lowercase().as_str() {
        "ride" => EntityId::Ride(RideId(entity_id_str.to_string())),
        "sos" => EntityId::Sos(SosId(entity_id_str.to_string())),
        _ => {
            return Err(AppError::InvalidRequest(format!(
                "Unknown entity_type: {}",
                entity_type
            )))
        }
    };
    let person_type = PersonType::from_str(person_type)
        .map_err(|_| AppError::InvalidRequest(format!("Invalid person_type: {}", person_type)))?;
    if person_type.is_bus_crew() {
        return Err(AppError::InvalidRequest(
            "bus crew (bus_conductor / bus_driver) does not support entity upsert; \
             they forward directly to Kafka"
                .to_string(),
        ));
    }
    let person_id = PersonId(request_body.person_id.clone());
    let merchant_id = &request_body.merchant_id;

    match &request_body.entity_info {
        EntityInfo::EntityCreate => {
            if entity_type.eq_ignore_ascii_case("sos") {
                return Err(AppError::InvalidRequest(
                    "EntityCreate is not supported for SOS".to_string(),
                ));
            }
            let entry = EntityEntry {
                entity_id: entity_id.clone(),
                broadcaster_ids: Vec::new(),
                broadcaster_configs: Vec::new(),
            };
            add_entity_for_person(
                &data.redis,
                merchant_id,
                person_type,
                &person_id,
                entity_type,
                entry,
                &data.redis_expiry,
            )
            .await?;
            set_person_by_entity(
                &data.redis,
                entity_type,
                entity_id_str,
                &person_id,
                &data.redis_expiry,
            )
            .await?;
            Ok(EntityUpsertResponse::APISuccess(APISuccess::default()))
        }
        EntityInfo::EntityStart => {
            let broadcaster_ids = if entity_type.eq_ignore_ascii_case("sos") {
                vec![entity_id_str.to_string()]
            } else {
                Vec::new()
            };
            let broadcaster_configs = if let Some(cfg) = request_body.broadcaster_config {
                let config = build_broadcaster_config(entity_id_str.to_string(), cfg);
                vec![config]
            } else {
                Vec::new()
            };
            let entry = EntityEntry {
                entity_id: entity_id.clone(),
                broadcaster_ids,
                broadcaster_configs,
            };
            add_entity_for_person(
                &data.redis,
                merchant_id,
                person_type,
                &person_id,
                entity_type,
                entry,
                &data.redis_expiry,
            )
            .await?;
            set_person_by_entity(
                &data.redis,
                entity_type,
                entity_id_str,
                &person_id,
                &data.redis_expiry,
            )
            .await?;
            Ok(EntityUpsertResponse::APISuccess(APISuccess::default()))
        }
        EntityInfo::EntityEnd { lat, lon } => {
            let batch_size = data.batch_size;
            let mut loc = get_entity_locations(
                &data.redis,
                merchant_id,
                person_type,
                &person_id,
                batch_size,
            )
            .await?;
            loc.push(Point {
                lat: *lat,
                lon: *lon,
            });
            // Remove only this entity type from the map, then clean up related keys.
            remove_entity_for_person(
                &data.redis,
                merchant_id,
                person_type,
                &person_id,
                entity_type,
            )
            .await?;
            entity_cleanup_generic(
                &data.redis,
                merchant_id,
                person_type,
                &person_id,
                entity_type,
                entity_id_str,
            )
            .await?;
            Ok(EntityUpsertResponse::EntityEnd { loc })
        }
    }
}
