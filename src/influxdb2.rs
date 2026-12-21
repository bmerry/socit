/* Copyright 2023, 2025 Bruce Merry
 *
 * This program is free software: you can redistribute it and/or modify it
 * under the terms of the GNU General Public License as published by the Free
 * Software Foundation, either version 3 of the License, or (at your option)
 * any later version.
 *
 * This program is distributed in the hope that it will be useful, but WITHOUT
 * ANY WARRANTY; without even the implied warranty of MERCHANTABILITY or
 * FITNESS FOR A PARTICULAR PURPOSE. See the GNU General Public License for
 * more details.
 *
 * You should have received a copy of the GNU General Public License along
 * with this program. If not, see <https://www.gnu.org/licenses/>.
 */

use async_trait::async_trait;
use jiff::Timestamp;
use log::{info, warn};
use serde::Deserialize;
use std::error::Error;
use std::time::Duration;

use crate::config::Influxdb2Config;
use crate::monitoring::{CoilUpdate, Monitor, SocUpdate};

#[derive(Deserialize, Clone, Copy, Debug, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
enum HealthCheckStatus {
    Pass,
    Fail,
}

#[derive(Deserialize)]
struct HealthCheck {
    status: HealthCheckStatus,
    message: Option<String>,
}

#[derive(Deserialize, Debug)]
struct ClientError {
    code: String,
    message: Option<String>,
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.message {
            Some(message) => write!(f, "client error: {} ({})", self.code, message),
            None => write!(f, "client error: {}", self.code),
        }
    }
}

impl Error for ClientError {}

#[derive(Clone, Copy, Debug, PartialEq)]
enum FieldValue {
    Float(f64),
    Bool(bool),
}

impl From<f64> for FieldValue {
    fn from(x: f64) -> Self {
        Self::Float(x)
    }
}

impl From<bool> for FieldValue {
    fn from(x: bool) -> Self {
        Self::Bool(x)
    }
}

pub struct Influxdb2Monitor {
    client: reqwest::Client,
    base: reqwest::Url,
    org: String,
    bucket: String,
}

/**
 * Generate a line of InfluxDB line protocol for one measurement.
 *
 * Note that it does not escape any special characters in the measurement
 * name or field names. It should thus only be used for constants.
 */
fn encode_write<'a>(
    measurement: &str,
    timestamp: Timestamp,
    fields: impl IntoIterator<Item = (&'a str, FieldValue)>,
) -> String {
    let mut line = measurement.to_string();
    let mut first = true;
    for (key, value) in fields.into_iter() {
        line.push(if first { ' ' } else { ',' });
        first = false;
        line.push_str(key);
        line.push('=');
        match value {
            FieldValue::Float(x) => {
                line.push_str(&x.to_string());
            }
            FieldValue::Bool(true) => {
                line.push_str("true");
            }
            FieldValue::Bool(false) => {
                line.push_str("false");
            }
        }
    }
    line.push(' ');
    line.push_str(&timestamp.as_second().to_string());
    line.push('\n');
    line
}

impl Influxdb2Monitor {
    async fn health(&self) -> Result<HealthCheck, Box<dyn Error>> {
        let response: reqwest::Response = self.client.get(self.base.join("health")?).send().await?;
        Ok(response.error_for_status()?.json::<HealthCheck>().await?)
    }

    async fn write<'a>(
        &self,
        measurement: &str,
        timestamp: Timestamp,
        fields: impl IntoIterator<Item = (&'_ str, FieldValue)>,
    ) -> Result<(), Box<dyn Error>> {
        let encoded = encode_write(measurement, timestamp, fields);
        let url = self.base.join("api/v2/write")?;
        let response = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .header(reqwest::header::ACCEPT, "application/json")
            .query(&[
                ("precision", "s"),
                ("org", self.org.as_str()),
                ("bucket", self.bucket.as_str()),
            ])
            .body(encoded)
            .send()
            .await?;

        let status_err = response.error_for_status_ref().map(|_| ());
        if let Ok(data) = response.json::<ClientError>().await {
            return Err(Box::new(data));
        }
        status_err?;
        Ok(())
    }

    pub async fn new(config: &Influxdb2Config) -> Result<Self, Box<dyn Error>> {
        let token_header = format!("Token {}", config.token);
        let mut token_header = reqwest::header::HeaderValue::from_str(&token_header)?;
        token_header.set_sensitive(true);

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::AUTHORIZATION, token_header);

        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(5))
            .build()?;
        let me = Self {
            client,
            base: reqwest::Url::parse(&config.host)?,
            org: config.org.to_owned(),
            bucket: config.bucket.to_owned(),
        };

        match me.health().await {
            Ok(health_check) => match health_check.status {
                HealthCheckStatus::Fail => match health_check.message {
                    Some(ref message) => {
                        warn!("Influxdb server is unhealthy: {message}");
                    }
                    None => {
                        warn!("Influxdb server is unhealthy");
                    }
                },
                HealthCheckStatus::Pass => {
                    info!(
                        "Successfully connected to Influxdb server at {}",
                        config.host
                    );
                }
            },
            Err(err) => {
                warn!("Could not connect to Influxdb server: {err}");
            }
        }
        Ok(me)
    }
}

#[async_trait]
impl Monitor for Influxdb2Monitor {
    async fn soc_update(&mut self, update: SocUpdate) -> Result<(), Box<dyn Error>> {
        let mut fields: Vec<(&str, FieldValue)> = vec![
            ("target_soc_low", update.target_soc_low.into()),
            ("target_soc_high", update.target_soc_high.into()),
            ("alarm_soc", update.alarm_soc.into()),
            ("target_soc_export_low", update.target_soc_export_low.into()),
            (
                "target_soc_export_high",
                update.target_soc_export_high.into(),
            ),
            ("current_soc", update.current_soc.into()),
            ("predicted_pv", update.predicted_pv.into()),
            ("is_loadshedding", update.is_loadshedding.into()),
        ];
        if let Some(next_change) = update.next_change {
            fields.push((
                "next_change_seconds",
                (next_change - update.time).as_secs_f64().into(),
            ));
        }
        self.write("socit", update.time, fields).await
    }

    async fn coil_update(&mut self, update: CoilUpdate) -> Result<(), Box<dyn Error>> {
        let mut fields: Vec<(&str, FieldValue)> = vec![("active", update.active.into())];
        if let Some(target) = update.target {
            fields.push(("target", target.into()));
        }
        if let Some(setting) = update.setting {
            fields.push(("setting", setting.into()));
        }
        self.write("socit-coil", update.time, fields).await
    }
}

#[cfg(test)]
mod test {
    use super::{FieldValue, encode_write};
    use jiff::Timestamp;

    #[test]
    fn test_encode_write() {
        let fields: &[(&str, FieldValue)] = &[
            ("my_float_field", (1.25).into()),
            ("my_true_field", true.into()),
            ("my_false_field", false.into()),
        ];
        let time = Timestamp::constant(1234567890, 987654321);
        let result = encode_write("measurement", time, fields.iter().cloned());
        assert_eq!(
            result,
            "measurement my_float_field=1.25,my_true_field=true,my_false_field=false 1234567890\n"
        );
    }
}
