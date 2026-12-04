/*  Copyright 2022-23, Juspay India Pvt Ltd
    This program is free software: you can redistribute it and/or modify it under the terms of the GNU Affero General Public License
    as published by the Free Software Foundation, either version 3 of the License, or (at your option) any later version. This program
    is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the implied warranty of MERCHANTABILITY
    or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public License for more details. You should have received a copy of
    the GNU Affero General Public License along with this program. If not, see <https://www.gnu.org/licenses/>.
*/
#![allow(clippy::expect_used)]

use std::{env::var, str::FromStr, sync::Arc};

use chrono::NaiveTime;
use rdkafka::{
    producer::{BaseProducer, FutureProducer},
    ClientConfig,
};
use reqwest::Url;
use rustc_hash::FxHashMap;
use serde::Deserialize;
use shared::redis::types::{RedisConnectionPool, RedisSettings};
use std::collections::HashMap;
use tokio::sync::{mpsc::Sender, RwLock};
use tracing::{error, info};

use crate::common::{geo_polygon::read_geo_polygon, route::read_route_data, types::*};
use crate::special_location::SpecialLocationCache;

use shared::tools::logger::LoggerConfig;

#[derive(Debug, Deserialize, Clone)]
pub struct AppConfig {
    pub port: u16,
    pub logger_cfg: LoggerConfig,
    pub redis_cfg: RedisConfig,
    pub replica_redis_cfg: Option<RedisConfig>,
    pub secondary_redis_cfg: Option<RedisConfig>,
    pub zone_to_redis_replica_mapping: Option<HashMap<String, String>>,
    pub workers: usize,
    pub drainer_delay: u64,
    pub drainer_size: usize,
    pub auth_url: String,
    pub auth_api_key: String,
    pub bulk_location_callback_url: String,
    pub bulk_location_pickup_callback_url: String,
    pub auth_token_expiry: u32,
    pub redis_expiry: u32,
    pub min_location_accuracy: f64,
    pub last_location_timstamp_expiry: u32,
    pub location_update_limit: usize,
    pub location_update_interval: u64,
    pub stop_detection: HashMap<VehicleType, HashMap<RideStatus, StopDetectionConfig>>,
    pub kafka_cfg: KafkaConfig,
    pub secondary_kafka_cfg: Option<KafkaConfig>,
    pub driver_location_update_topic: String,
    #[serde(default)]
    pub driver_nearby_debug_topic: Option<String>,
    #[serde(default)]
    pub gtfs_id_to_topic: HashMap<String, String>,
    /// 7 is ~153m x 153m per cell.
    #[serde(default = "default_crowdsourced_geohash_precision")]
    pub crowdsourced_geohash_precision: usize,
    /// Forwards even if the geohash cell hasn't changed, so a stationary bus keeps refreshing.
    #[serde(default = "default_crowdsourced_min_forward_interval_secs")]
    pub crowdsourced_min_forward_interval_secs: u32,
    #[serde(default = "default_crowdsourced_max_timestamp_skew_secs")]
    pub crowdsourced_max_timestamp_skew_secs: i64,
    #[serde(default = "default_crowdsourced_max_speed_kmph")]
    pub crowdsourced_max_speed_kmph: f64,
    pub crowdsourced_api_key: String,
    pub batch_size: i64,
    pub bucket_size: u64,
    pub nearby_bucket_threshold: u64,
    pub driver_location_accuracy_buffer: f64,
    pub pickup_instruction_notification_threshold: f64,
    pub arriving_notification_threshold: f64,
    pub pickup_notification_threshold: f64,
    #[serde(default)]
    pub drop_arriving_notification_threshold: Option<f64>,
    pub driver_reached_destination_buffer: f64,
    #[serde(deserialize_with = "deserialize_url")]
    pub driver_reached_destination_callback_url: Url,
    pub driver_source_departed_buffer: f64,
    #[serde(deserialize_with = "deserialize_url")]
    pub driver_source_departed_callback_url: Url,
    pub blacklist_merchants: Vec<String>,
    pub request_timeout: u64,
    pub log_unprocessible_req_body: Vec<String>,
    pub max_allowed_req_size: usize,
    pub driver_location_delay_in_sec: i64,
    pub driver_location_delay_for_new_ride_sec: i64,
    pub trigger_fcm_callback_url: String,
    pub trigger_fcm_callback_url_bap: String,
    pub apns_url: String,
    pub detection_violation_config:
        HashMap<VehicleType, HashMap<RideStatus, HashMap<DetectionType, ViolationDetectionConfig>>>,
    pub detection_anti_violation_config:
        HashMap<VehicleType, HashMap<RideStatus, HashMap<DetectionType, ViolationDetectionConfig>>>,
    #[serde(deserialize_with = "deserialize_url")]
    pub google_compute_route_url: Url,
    pub google_api_key: String,
    pub route_geo_json_config: S3Config,
    #[serde(deserialize_with = "deserialize_url")]
    pub osrm_distance_matrix_base_url: Url,
    pub duration_cache_time_slots: Vec<NaiveTime>,
    pub external_gps_api_key: String,
    pub rider_auth_url: String,
    pub rider_auth_api_key: String,
    pub rider_auth_token_expiry: u32,
    pub special_location_list_base_url: Option<String>,
    /// Merchant operating city id -> its shared-cab fleet (gtfs id).
    #[serde(default)]
    pub shared_cab_gtfs_id_by_city: HashMap<String, String>,
    #[serde(default)]
    pub vehicle_trip_owner_resolve_url: Option<String>,
    #[serde(default = "default_vehicle_trip_owner_cache_secs")]
    pub vehicle_trip_owner_cache_secs: u32,
    #[serde(default = "default_vehicle_trip_owner_failure_cache_secs")]
    pub vehicle_trip_owner_failure_cache_secs: u32,
    #[serde(default = "default_vehicle_trip_owner_resolve_timeout_ms")]
    pub vehicle_trip_owner_resolve_timeout_ms: u64,
    #[serde(default)]
    pub enable_special_location_bucketing: bool,
    #[serde(default = "default_queue_expiry")]
    pub queue_expiry_seconds: u64,
    #[serde(default = "default_queue_position_range_offset")]
    pub queue_position_range_offset: u64,
    /// Number of consecutive out-of-geofence pings required before we remove
    /// a driver from the special-location queue. Prevents a single noisy GPS
    /// ping from evicting the driver and forcing them to re-queue at the tail.
    /// Set to 1 to disable hysteresis (legacy behavior).
    #[serde(default = "default_queue_exit_hysteresis_threshold")]
    pub queue_exit_hysteresis_threshold: u32,
    /// When true, suppress `PossibleExit` actions while the special-location
    /// cache reports zero polygons for the driver's city. Prevents mass
    /// eviction during cache (re)loads or missing-city states.
    #[serde(default = "default_true")]
    pub enable_queue_cache_empty_guard: bool,
    /// TTL (in seconds) for the per-driver special-location entry timestamp.
    /// While this key is alive, a driver who exits and re-enters the geofence
    /// will keep their original queue position instead of being placed at the
    /// tail. Defaults to 1800 (30 minutes).
    #[serde(default = "default_special_location_entry_ts_ttl")]
    pub special_location_entry_ts_ttl_sec: u64,
    /// Cloud this LTS deployment runs in ("AWS" / "GCP"). Absent or
    /// unparseable => UNAVAILABLE (cross-cloud forwarding disabled).
    #[serde(default)]
    pub cloud_type: Option<String>,
    /// Cloud name -> base URL of that cloud's LTS deployment, used to
    /// forward driver location updates to the owning cloud.
    #[serde(default)]
    pub cloud_lts_url_mapping: Option<HashMap<String, String>>,
}

fn default_queue_expiry() -> u64 {
    86400
}

fn default_crowdsourced_geohash_precision() -> usize {
    7
}

fn default_crowdsourced_min_forward_interval_secs() -> u32 {
    10
}

fn default_crowdsourced_max_timestamp_skew_secs() -> i64 {
    120
}

fn default_crowdsourced_max_speed_kmph() -> f64 {
    100.0
}

fn default_queue_position_range_offset() -> u64 {
    2
}

fn default_queue_exit_hysteresis_threshold() -> u32 {
    3
}

fn default_true() -> bool {
    true
}

fn default_special_location_entry_ts_ttl() -> u64 {
    1800 // 30 minutes
}

fn default_vehicle_trip_owner_cache_secs() -> u32 {
    300
}

fn default_vehicle_trip_owner_failure_cache_secs() -> u32 {
    180
}

fn default_vehicle_trip_owner_resolve_timeout_ms() -> u64 {
    5000
}

#[derive(Debug, Deserialize, Clone)]
pub struct KafkaConfig {
    pub kafka_key: String,
    pub kafka_host: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct S3Config {
    pub bucket: String,
    pub prefix: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RedisConfig {
    pub redis_host: String,
    pub redis_port: u16,
    pub redis_pool_size: usize,
    pub redis_partition: usize,
    pub reconnect_max_attempts: u32,
    pub reconnect_delay: u32,
    pub default_ttl: u32,
    pub default_hash_ttl: u32,
    pub stream_read_count: u64,
    pub broadcast_channel_capacity: usize,
}

#[derive(Debug, Deserialize, Clone)]
pub struct StopDetectionConfig {
    #[serde(deserialize_with = "deserialize_url")]
    pub stop_detection_update_callback_url: Url,
    pub max_eligible_stop_speed_threshold: Option<f64>,
    pub radius_threshold_meters: u64,
    pub min_points_within_radius_threshold: usize,
    pub enable_onride_stop_detection: bool,
}

pub fn deserialize_url<'de, D>(deserializer: D) -> Result<Url, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    Url::parse(&s).map_err(serde::de::Error::custom)
}

#[derive(Clone)]
pub struct AppState {
    pub redis: Arc<RedisConnectionPool>,
    pub secondary_redis: Option<Arc<RedisConnectionPool>>,
    pub use_secondary_lts_redis: bool,
    pub sender: Sender<(
        Dimensions,
        Latitude,
        Longitude,
        TimeStamp,
        TimeStamp,
        DriverId,
    )>,
    pub drainer_delay: u64,
    pub drainer_size: usize,
    pub polygon: Vec<MultiPolygonBody>,
    pub blacklist_polygon: Vec<MultiPolygonBody>,
    pub bus_depot_polygon: Vec<MultiPolygonBody>,
    pub auth_url: Url,
    pub auth_api_key: String,
    pub bulk_location_callback_url: Url,
    pub bulk_location_pickup_callback_url: Url,
    pub auth_token_expiry: u32,
    pub redis_expiry: u32,
    pub min_location_accuracy: Accuracy,
    pub stop_detection: HashMap<VehicleType, HashMap<RideStatus, StopDetectionConfig>>,
    pub last_location_timstamp_expiry: u32,
    pub location_update_limit: usize,
    pub location_update_interval: u64,
    pub producer: Option<FutureProducer>,
    pub secondary_producer: Option<FutureProducer>,
    pub enqueue_producer: Option<Arc<BaseProducer>>,
    pub enqueue_secondary_producer: Option<Arc<BaseProducer>>,
    pub driver_location_update_topic: String,
    pub driver_nearby_debug_topic: Option<String>,
    pub gtfs_id_to_topic: HashMap<String, String>,
    pub crowdsourced_geohash_precision: usize,
    pub crowdsourced_min_forward_interval_secs: u32,
    pub crowdsourced_max_timestamp_skew_secs: i64,
    pub crowdsourced_max_speed_kmph: f64,
    pub crowdsourced_api_key: String,
    pub batch_size: i64,
    pub bucket_size: u64,
    pub nearby_bucket_threshold: u64,
    pub driver_location_accuracy_buffer: f64,
    pub driver_reached_destination_buffer: f64,
    pub driver_reached_destination_callback_url: Url,
    pub driver_source_departed_buffer: f64,
    pub driver_source_departed_callback_url: Url,
    pub blacklist_merchants: Vec<MerchantId>,
    pub max_allowed_req_size: usize,
    pub log_unprocessible_req_body: Vec<String>,
    pub request_timeout: u64,
    pub driver_location_delay_in_sec: i64,
    pub driver_location_delay_for_new_ride_sec: i64,
    pub trigger_fcm_callback_url: Url,
    pub trigger_fcm_callback_url_bap: Url,
    pub apns_url: Url,
    pub pickup_instruction_notification_threshold: f64,
    pub pickup_notification_threshold: f64,
    pub arriving_notification_threshold: f64,
    pub drop_arriving_notification_threshold: Option<f64>,
    pub detection_violation_config:
        HashMap<VehicleType, HashMap<RideStatus, HashMap<DetectionType, ViolationDetectionConfig>>>,
    pub detection_anti_violation_config:
        HashMap<VehicleType, HashMap<RideStatus, HashMap<DetectionType, ViolationDetectionConfig>>>,
    pub routes: Arc<RwLock<FxHashMap<String, Route>>>,
    pub google_compute_route_url: Url,
    pub google_api_key: String,
    pub route_geo_json_config: S3Config,
    pub osrm_distance_matrix_base_url: Url,
    pub duration_cache_time_slots: Vec<NaiveTime>,
    pub external_gps_api_key: String,
    pub rider_auth_url: Url,
    pub rider_auth_api_key: String,
    pub rider_auth_token_expiry: u32,
    pub special_location_list_base_url: Option<Url>,
    pub shared_cab_gtfs_id_by_city: HashMap<String, String>,
    pub vehicle_trip_owner_resolve_url: Option<Url>,
    pub vehicle_trip_owner_cache_secs: u32,
    pub vehicle_trip_owner_failure_cache_secs: u32,
    pub vehicle_trip_owner_resolve_timeout_ms: u64,
    pub enable_special_location_bucketing: bool,
    pub special_location_cache: SpecialLocationCache,
    pub queue_expiry_seconds: u64,
    pub queue_position_range_offset: u64,
    pub queue_exit_hysteresis_threshold: u32,
    pub enable_queue_cache_empty_guard: bool,
    pub special_location_entry_ts_ttl_sec: u64,
    pub cloud_type: CloudType,
    pub cloud_lts_url_mapping: HashMap<CloudType, Url>,
    /// Long-lived HTTP client for cross-cloud forwards. Built once at startup
    /// so forwards reuse pooled connections instead of paying a client build
    /// plus TCP/TLS handshake on every driver ping (reqwest::Client is a
    /// cheap Arc handle to clone).
    pub forward_client: reqwest::Client,
}

impl AppState {
    pub async fn new(
        app_config: AppConfig,
        sender: Sender<(
            Dimensions,
            Latitude,
            Longitude,
            TimeStamp,
            TimeStamp,
            DriverId,
        )>,
    ) -> AppState {
        let use_secondary_lts_redis = var("RUN_IN_SECONDARY_LTS_REDIS")
            .map(|val| val.to_lowercase() == "true")
            .unwrap_or(false); // default: false — use primary Redis for queue operations

        let pod_zone = var("POD_ZONE").ok();
        let new_replica_host = pod_zone
            .as_ref()
            .and_then(|zone| app_config.zone_to_redis_replica_mapping.as_ref()?.get(zone))
            .cloned();

        let redis = Arc::new(
            RedisConnectionPool::new(
                RedisSettings::new(
                    app_config.redis_cfg.redis_host,
                    app_config.redis_cfg.redis_port,
                    app_config.redis_cfg.redis_pool_size,
                    app_config.redis_cfg.redis_partition,
                    app_config.redis_cfg.reconnect_max_attempts,
                    app_config.redis_cfg.reconnect_delay,
                    app_config.redis_cfg.default_ttl,
                    app_config.redis_cfg.default_hash_ttl,
                    app_config.redis_cfg.stream_read_count,
                    app_config.redis_cfg.broadcast_channel_capacity,
                ),
                app_config.replica_redis_cfg.map(|mut replica_redis_cfg| {
                    if let Some(host) = new_replica_host {
                        replica_redis_cfg.redis_host = host;
                    }
                    RedisSettings::new(
                        replica_redis_cfg.redis_host,
                        replica_redis_cfg.redis_port,
                        replica_redis_cfg.redis_pool_size,
                        replica_redis_cfg.redis_partition,
                        replica_redis_cfg.reconnect_max_attempts,
                        replica_redis_cfg.reconnect_delay,
                        replica_redis_cfg.default_ttl,
                        replica_redis_cfg.default_hash_ttl,
                        replica_redis_cfg.stream_read_count,
                        replica_redis_cfg.broadcast_channel_capacity,
                    )
                }),
            )
            .await
            .expect("Failed to create Generic Redis connection pool"),
        );

        let secondary_redis: Option<Arc<RedisConnectionPool>> = match app_config.secondary_redis_cfg
        {
            Some(secondary_cfg) => {
                match RedisConnectionPool::new(
                    RedisSettings::new(
                        secondary_cfg.redis_host,
                        secondary_cfg.redis_port,
                        secondary_cfg.redis_pool_size,
                        secondary_cfg.redis_partition,
                        secondary_cfg.reconnect_max_attempts,
                        secondary_cfg.reconnect_delay,
                        secondary_cfg.default_ttl,
                        secondary_cfg.default_hash_ttl,
                        secondary_cfg.stream_read_count,
                        secondary_cfg.broadcast_channel_capacity,
                    ),
                    None,
                )
                .await
                {
                    Ok(pool) => {
                        info!(
                            tag = "[Redis Connection]",
                            "Secondary Redis connected successfully"
                        );
                        Some(Arc::new(pool))
                    }
                    Err(err) => {
                        error!(
                            tag = "[Redis Connection]",
                            "Error connecting to secondary Redis: {err}"
                        );
                        None
                    }
                }
            }
            None => None,
        };

        let geo_config_path = var("GEO_CONFIG").unwrap_or_else(|_| "./geo_config".to_string());
        let polygons = read_geo_polygon(&geo_config_path).expect("Failed to read geoJSON");

        let routes = read_route_data(
            &redis,
            &app_config.route_geo_json_config.bucket,
            &app_config.route_geo_json_config.prefix,
            &app_config.google_compute_route_url,
            &app_config.google_api_key,
            false,
        )
        .await
        .unwrap_or_else(|err| {
            error!("[ROUTE_DATA_LOAD_FAILED] : {:?}", err);
            FxHashMap::default()
        });

        // TODO: When the new special location API is released, remove this old blacklist loading and use the new implementation (see SPECIAL_LOCATION_DRIVERS_PLAN.md).
        let blacklist_geo_config_path =
            var("BLACKLIST_GEO_CONFIG").unwrap_or_else(|_| "./blacklist_geo_config".to_string());
        let blacklist_polygons = read_geo_polygon(&blacklist_geo_config_path)
            .expect("Failed to read specialzone geoJSON");

        let bus_depot_geo_config_path =
            var("BUS_DEPOT_GEO_CONFIG").unwrap_or_else(|_| "./bus_depot_geo_config".to_string());
        let bus_depot_polygons =
            read_geo_polygon(&bus_depot_geo_config_path).expect("Failed to read bus depot geoJSON");

        let primary_kafka_cfg = ClientConfig::new()
            .set(
                app_config.kafka_cfg.kafka_key,
                app_config.kafka_cfg.kafka_host,
            )
            .set("compression.type", "lz4")
            .to_owned();

        let producer: Option<FutureProducer> = match primary_kafka_cfg.create() {
            Ok(val) => Some(val),
            Err(err) => {
                error!(
                    tag = "[Kafka Connection]",
                    "Error connecting to kafka config: {err}"
                );
                None
            }
        };

        let enqueue_producer: Option<Arc<BaseProducer>> = match primary_kafka_cfg
            .clone()
            .set("request.required.acks", "0")
            .create()
        {
            Ok(val) => Some(Arc::new(val)),
            Err(err) => {
                error!(
                    tag = "[Kafka Connection]",
                    "Error creating enqueue_producer: {err}"
                );
                None
            }
        };

        let (secondary_producer, enqueue_secondary_producer) = match app_config.secondary_kafka_cfg
        {
            Some(secondary_cfg) => {
                let secondary_kafka_cfg = ClientConfig::new()
                    .set(secondary_cfg.kafka_key, secondary_cfg.kafka_host)
                    .set("compression.type", "lz4")
                    .to_owned();

                let fut: Option<FutureProducer> = match secondary_kafka_cfg.create() {
                    Ok(val) => {
                        info!(
                            tag = "[Kafka Connection]",
                            "Secondary Kafka producer connected successfully"
                        );
                        Some(val)
                    }
                    Err(err) => {
                        error!(
                            tag = "[Kafka Connection]",
                            "Error connecting to secondary kafka config: {err}"
                        );
                        None
                    }
                };

                let enq: Option<Arc<BaseProducer>> = match secondary_kafka_cfg
                    .clone()
                    .set("request.required.acks", "0")
                    .create()
                {
                    Ok(val) => Some(Arc::new(val)),
                    Err(err) => {
                        error!(
                            tag = "[Kafka Connection]",
                            "Error creating enqueue_secondary_producer: {err}"
                        );
                        None
                    }
                };

                (fut, enq)
            }
            None => (None, None),
        };

        let blacklist_merchants = app_config
            .blacklist_merchants
            .into_iter()
            .map(MerchantId)
            .collect::<Vec<MerchantId>>();

        // Keep detection configs with RideStatus layer
        let detection_violation_config = app_config.detection_violation_config;
        let detection_anti_violation_config = app_config.detection_anti_violation_config;

        let cloud_type = match app_config.cloud_type.as_deref() {
            Some(cloud_type_str) => CloudType::from_str(cloud_type_str).unwrap_or_else(|_| {
                error!(
                    tag = "[Cloud Type]",
                    "Failed to parse cloud_type '{}', defaulting to UNAVAILABLE", cloud_type_str
                );
                CloudType::UNAVAILABLE
            }),
            None => CloudType::UNAVAILABLE,
        };

        let cloud_lts_url_mapping: HashMap<CloudType, Url> = app_config
            .cloud_lts_url_mapping
            .unwrap_or_default()
            .into_iter()
            .filter_map(
                |(cloud, url)| match (CloudType::from_str(&cloud), Url::parse(&url)) {
                    (Ok(cloud), Ok(url)) => Some((cloud, url)),
                    _ => {
                        error!(
                            tag = "[Cloud LTS Url Mapping]",
                            "Skipping invalid cloud_lts_url_mapping entry: '{}' -> '{}'",
                            cloud,
                            url
                        );
                        None
                    }
                },
            )
            .collect();

        AppState {
            redis,
            secondary_redis,
            use_secondary_lts_redis,
            drainer_delay: app_config.drainer_delay,
            drainer_size: app_config.drainer_size,
            sender,
            polygon: polygons,
            blacklist_polygon: blacklist_polygons,
            bus_depot_polygon: bus_depot_polygons,
            auth_url: Url::parse(app_config.auth_url.as_str()).expect("Failed to parse auth_url."),
            auth_api_key: app_config.auth_api_key,
            bulk_location_callback_url: Url::parse(app_config.bulk_location_callback_url.as_str())
                .expect("Failed to parse bulk_location_callback_url."),
            bulk_location_pickup_callback_url: Url::parse(
                app_config.bulk_location_pickup_callback_url.as_str(),
            )
            .expect("Failed to parse bulk_location_pickup_callback_url."),
            auth_token_expiry: app_config.auth_token_expiry,
            min_location_accuracy: Accuracy(app_config.min_location_accuracy),
            redis_expiry: app_config.redis_expiry,
            last_location_timstamp_expiry: app_config.last_location_timstamp_expiry,
            location_update_limit: app_config.location_update_limit,
            location_update_interval: app_config.location_update_interval,
            producer,
            secondary_producer,
            enqueue_producer,
            enqueue_secondary_producer,
            driver_location_update_topic: app_config.driver_location_update_topic,
            driver_nearby_debug_topic: app_config.driver_nearby_debug_topic,
            gtfs_id_to_topic: app_config.gtfs_id_to_topic,
            crowdsourced_geohash_precision: app_config.crowdsourced_geohash_precision,
            crowdsourced_min_forward_interval_secs: app_config
                .crowdsourced_min_forward_interval_secs,
            crowdsourced_max_timestamp_skew_secs: app_config.crowdsourced_max_timestamp_skew_secs,
            crowdsourced_max_speed_kmph: app_config.crowdsourced_max_speed_kmph,
            crowdsourced_api_key: app_config.crowdsourced_api_key,
            batch_size: app_config.batch_size,
            bucket_size: app_config.bucket_size,
            nearby_bucket_threshold: app_config.nearby_bucket_threshold,
            driver_location_accuracy_buffer: app_config.driver_location_accuracy_buffer,
            driver_reached_destination_buffer: app_config.driver_reached_destination_buffer,
            driver_reached_destination_callback_url: app_config
                .driver_reached_destination_callback_url,
            driver_source_departed_buffer: app_config.driver_source_departed_buffer,
            driver_source_departed_callback_url: app_config.driver_source_departed_callback_url,
            max_allowed_req_size: app_config.max_allowed_req_size,
            log_unprocessible_req_body: app_config.log_unprocessible_req_body,
            request_timeout: app_config.request_timeout,
            blacklist_merchants,
            stop_detection: app_config.stop_detection.clone(),
            driver_location_delay_in_sec: app_config.driver_location_delay_in_sec,
            driver_location_delay_for_new_ride_sec: app_config
                .driver_location_delay_for_new_ride_sec,
            trigger_fcm_callback_url: Url::parse(app_config.trigger_fcm_callback_url.as_str())
                .expect("Failed to parse fcm_callback_url."),
            trigger_fcm_callback_url_bap: Url::parse(
                app_config.trigger_fcm_callback_url_bap.as_str(),
            )
            .expect("Failed to parse fcm_callback_url_bap."),
            apns_url: Url::parse(app_config.apns_url.as_str()).expect("Failed to parse apns_url."),
            pickup_instruction_notification_threshold: app_config
                .pickup_instruction_notification_threshold,
            pickup_notification_threshold: app_config.pickup_notification_threshold,
            arriving_notification_threshold: app_config.arriving_notification_threshold,
            drop_arriving_notification_threshold: app_config.drop_arriving_notification_threshold,
            detection_violation_config,
            detection_anti_violation_config,
            routes: Arc::new(RwLock::new(routes)),
            google_compute_route_url: app_config.google_compute_route_url,
            google_api_key: app_config.google_api_key,
            route_geo_json_config: app_config.route_geo_json_config,
            osrm_distance_matrix_base_url: app_config.osrm_distance_matrix_base_url,
            duration_cache_time_slots: app_config.duration_cache_time_slots,
            external_gps_api_key: app_config.external_gps_api_key,
            rider_auth_url: Url::parse(app_config.rider_auth_url.as_str())
                .expect("Failed to parse rider_auth_url."),
            rider_auth_api_key: app_config.rider_auth_api_key,
            rider_auth_token_expiry: app_config.rider_auth_token_expiry,
            special_location_list_base_url: app_config
                .special_location_list_base_url
                .as_ref()
                .and_then(|s| Url::parse(s).ok()),
            shared_cab_gtfs_id_by_city: app_config.shared_cab_gtfs_id_by_city,
            vehicle_trip_owner_resolve_url: app_config
                .vehicle_trip_owner_resolve_url
                .as_ref()
                .and_then(|s| Url::parse(s).ok()),
            vehicle_trip_owner_cache_secs: app_config.vehicle_trip_owner_cache_secs,
            vehicle_trip_owner_failure_cache_secs: app_config.vehicle_trip_owner_failure_cache_secs,
            vehicle_trip_owner_resolve_timeout_ms: app_config.vehicle_trip_owner_resolve_timeout_ms,
            enable_special_location_bucketing: app_config.enable_special_location_bucketing,
            special_location_cache: Arc::new(RwLock::new(FxHashMap::default())),
            queue_expiry_seconds: app_config.queue_expiry_seconds,
            queue_position_range_offset: app_config.queue_position_range_offset,
            queue_exit_hysteresis_threshold: app_config.queue_exit_hysteresis_threshold,
            enable_queue_cache_empty_guard: app_config.enable_queue_cache_empty_guard,
            special_location_entry_ts_ttl_sec: app_config.special_location_entry_ts_ttl_sec,
            cloud_type,
            cloud_lts_url_mapping,
            // Pool settings mirror the ERSS provider client. pool_idle_timeout
            // stays below typical LB idle timeouts (~60s) so a forward never
            // picks up a connection the peer's load balancer already closed.
            // No request timeout here: the RequestTimeout middleware already
            // bounds the whole request, forward included.
            forward_client: reqwest::Client::builder()
                .pool_max_idle_per_host(10)
                .pool_idle_timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
        }
    }

    /// Returns the Redis pool to use for special-location queue operations.
    /// When `RUN_IN_SECONDARY_LTS_REDIS=true` and a secondary pool is configured,
    /// returns the secondary pool; otherwise falls back to the primary.
    pub fn queue_redis(&self) -> Arc<RedisConnectionPool> {
        if self.use_secondary_lts_redis {
            if let Some(ref secondary) = self.secondary_redis {
                return secondary.clone();
            }
        }
        self.redis.clone()
    }
}
