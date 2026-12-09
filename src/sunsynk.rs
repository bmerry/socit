/* Copyright 2023-2025 Bruce Merry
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
use jiff::civil::{DateTime, Time};
use jiff::{Span, Unit};
use log::info;
use std::io::ErrorKind;
use tokio_modbus::client::Context;
use tokio_modbus::prelude::{Reader, Writer};
use tokio_modbus::slave::Slave;

use super::inverter::{CoilInfo, Info, Inverter, Result};

const NUM_PROGRAMS: usize = 6;
const REG_CLOCK: u16 = 22;
const REG_BATTERY_CAPACITY_AH: u16 = 204;
const REG_BATTERY_RESTART_VOLTAGE: u16 = 221;
const REG_BATTERY_POWER: u16 = 190; // positive for discharge
// const REG_GRID_CHARGE_CURRENT: u16 = 230;
const REG_SOC: u16 = 184;
const REG_PROGRAM_TIME: u16 = 250;
const REG_PROGRAM_SOC: u16 = 268;
const REG_TRICKLE: u16 = 206;
const REG_COIL_POWER: u16 = 172;
const REG_INVERTER_POWER: u16 = 167;
const REG_SYSTEM_MODE: u16 = 244;
const REG_EXPORT_POWER: u16 = 245;
const REG_EXPORT_ENABLED: u16 = 247;

pub struct SunsynkInverter {
    ctx: Context,
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub struct Program {
    pub time: Time,
    pub soc: u16, // %
}

/// Decode time from a modbus register.
///
/// If the stored time does not represent a valid time of day, returns None.
fn decode_time(raw: u16) -> Option<Time> {
    // The time is stored as hours * 100 + minutes.
    let h = (raw / 100).try_into().ok()?;
    let m = (raw % 100).try_into().ok()?;
    Time::new(h, m, 0, 0).ok()
}

/// Encode time to store in a modbus register.
///
/// The seconds part of the time is ignored.
fn encode_time(time: Time) -> u16 {
    (time.hour() as u16) * 100 + (time.minute() as u16)
}

/// Convert state of charge to u16 and clamp
fn round_soc(soc: f64) -> u16 {
    if soc < 0.0 {
        0
    } else if soc >= 100.0 {
        100
    } else {
        // .round() seems to be broken on Raspberry Pi
        (soc + 0.5) as u16
    }
}

/// Construct programs to load
fn make_programs(target: f64, fallback: f64, now_local: DateTime) -> [Program; NUM_PROGRAMS] {
    let target = round_soc(target);
    let fallback = round_soc(fallback);
    let mut programs = [Program::default(); NUM_PROGRAMS];
    // The inverter truncates program times to the nearest 5 minutes.
    // Set target in a 20-minute window around the current time.
    let step = Span::new().minutes(5);
    let rounding = (Unit::Minute, 5);
    programs[0].time = (now_local - step * 2).round(rounding).unwrap().time();
    programs[1].time = (now_local + step * 2).round(rounding).unwrap().time();
    // Fill in the rest with 5-minute intervals
    for i in 2..NUM_PROGRAMS {
        programs[i].time = programs[i - 1].time + step;
    }
    // Set target for the current program, fallback_soc for the rest
    programs[0].soc = target;
    for program in programs[1..NUM_PROGRAMS].iter_mut() {
        program.soc = fallback;
    }
    // In some cases the programs will wrap past midnight. Cycle things to keep
    // the start times sorted.
    for i in 1..NUM_PROGRAMS {
        if programs[i].time < programs[i - 1].time {
            programs.rotate_left(i);
            break;
        }
    }
    programs
}

impl SunsynkInverter {
    fn connect(device: &str, modbus_id: u8) -> Context {
        let slave = Slave(modbus_id);
        match device.parse() {
            Ok(socket_addr) => modbus_robust::new_tcp_slave(socket_addr, slave),
            Err(_) => {
                // Not an address. Try it as a device file for serial
                modbus_robust::new_rtu_slave(device, 9600, slave)
            }
        }
    }

    async fn read(&mut self, addr: u16, cnt: u16) -> Result<Vec<u16>> {
        Ok(self.ctx.read_holding_registers(addr, cnt).await??)
    }

    async fn read_one(&mut self, addr: u16) -> Result<u16> {
        Ok(self.read(addr, 1).await?[0])
    }

    async fn write(&mut self, addr: u16, words: &[u16]) -> Result<()> {
        /* Avoid writing a value that's the same as the current value,
         * to avoid wearing out EEPROM (although possibly the firmware
         * already does this).
         */
        let old = self.read(addr, words.len() as u16).await?;
        if words != old {
            self.ctx.write_multiple_registers(addr, words).await??;
        }
        Ok(())
    }

    pub fn new(device: &str, modbus_id: u8) -> Self {
        Self {
            ctx: Self::connect(device, modbus_id),
        }
    }

    async fn get_program_field(
        &mut self,
        programs: &mut [Program],
        start: u16,
        apply: impl Fn(&mut Program, u16),
    ) -> Result<()> {
        let values = self.read(start, NUM_PROGRAMS as u16).await?;
        for (program, value) in programs.iter_mut().zip(values) {
            apply(program, value);
        }
        Ok(())
    }

    async fn set_program_field(
        &mut self,
        programs: &[Program],
        start: u16,
        get: impl Fn(&Program) -> u16,
    ) -> Result<()> {
        let mut values = [0u16; NUM_PROGRAMS];
        for (program, value) in programs.iter().zip(values.iter_mut()) {
            *value = get(program);
        }
        self.write(start, &values).await
    }

    pub async fn get_programs(&mut self) -> Result<[Program; NUM_PROGRAMS]> {
        let mut programs = [Program::default(); NUM_PROGRAMS];
        self.get_program_field(&mut programs, REG_PROGRAM_TIME, |program, x| {
            program.time = decode_time(x).unwrap_or_default();
        })
        .await?;
        self.get_program_field(&mut programs, REG_PROGRAM_SOC, |program, x| {
            program.soc = x;
        })
        .await?;
        Ok(programs)
    }

    pub async fn set_programs(&mut self, programs: &[Program; NUM_PROGRAMS]) -> Result<()> {
        self.set_program_field(programs, REG_PROGRAM_TIME, |program| {
            encode_time(program.time)
        })
        .await?;
        self.set_program_field(programs, REG_PROGRAM_SOC, |program| program.soc)
            .await?;
        Ok(())
    }

    pub async fn get_clock(&mut self) -> Result<DateTime> {
        let data = self.read(REG_CLOCK, 3).await?;
        let year = 2000 + (data[0] >> 8) as i16;
        let month = (data[0] & 0xff) as i8;
        let day = (data[1] >> 8) as i8;
        let hour = (data[1] & 0xff) as i8;
        let minute = (data[2] >> 8) as i8;
        let second = (data[2] & 0xff) as i8;
        Ok(DateTime::new(year, month, day, hour, minute, second, 0)
            .map_err(|_| std::io::Error::from(ErrorKind::InvalidData))?)
    }
}

#[async_trait]
impl Inverter for SunsynkInverter {
    async fn get_info(&mut self) -> Result<Info> {
        let capacity_ah = self.read_one(REG_BATTERY_CAPACITY_AH).await? as f64;
        // There are many voltages (low, restart, equalisation, float... this one seems
        // as good as any.
        let voltage = self.read_one(REG_BATTERY_RESTART_VOLTAGE).await? as f64 * 0.01;
        let export_power = self.read_one(REG_EXPORT_POWER).await? as f64;
        let export_enabled = self.read_one(REG_EXPORT_ENABLED).await? != 0;
        Ok(Info {
            capacity: capacity_ah * voltage,
            export_power,
            export_enabled,
        })
    }

    async fn get_soc(&mut self) -> Result<f64> {
        Ok(self.read_one(REG_SOC).await? as f64)
    }

    async fn get_net_production(&mut self) -> Result<f64> {
        let battery = self.read_one(REG_BATTERY_POWER).await? as i16 as f64;
        // TODO: what if there isn't a coil?
        let coil = self.read_one(REG_COIL_POWER).await? as i16 as f64;
        Ok(-battery - coil)
    }

    async fn set_min_soc(&mut self, target: f64, fallback: f64) -> Result<()> {
        let dt = self.get_clock().await?;
        let programs = make_programs(target, fallback, dt);
        for (i, program) in programs.iter().enumerate() {
            info!(
                "Setting program {} to {}: {}",
                i + 1,
                program.time,
                program.soc
            );
        }
        self.set_programs(&programs).await
    }

    async fn get_coil(&mut self) -> Result<Option<CoilInfo>> {
        let coil = self.read_one(REG_COIL_POWER).await? as i16 as f64;
        let inverter = self.read_one(REG_INVERTER_POWER).await? as i16 as f64;
        let mode = self.read_one(REG_SYSTEM_MODE).await?;
        Ok(Some(CoilInfo {
            coil,
            inverter,
            coil_active: mode == 2,
        }))
    }

    async fn set_trickle(&mut self, trickle: f64) -> Result<()> {
        let trickle = (trickle / 10.0).round() * 10.0; // UI only supports multiples of 10W
        let trickle = trickle.clamp(0.0, 32760.0).round() as u16;
        self.write(REG_TRICKLE, &[trickle, 0]).await
    }

    async fn set_full_export(&mut self, enable: bool) -> Result<()> {
        // TODO check the settings!
        let value = if enable { 0 } else { 2 };
        self.write(REG_SYSTEM_MODE, &[value]).await
    }
}

#[cfg(test)]
mod test {
    use crate::sunsynk::*;
    use jiff::civil::Time;

    #[test]
    fn test_encode_time() {
        assert_eq!(encode_time(Time::constant(0, 1, 0, 0)), 1);
        assert_eq!(encode_time(Time::constant(10, 33, 17, 0)), 1033);
        assert_eq!(encode_time(Time::constant(23, 11, 00, 0)), 2311);
    }

    #[test]
    fn test_decode_time() {
        assert_eq!(decode_time(1), Some(Time::constant(0, 1, 0, 0)));
        assert_eq!(decode_time(1033), Some(Time::constant(10, 33, 0, 0)));
        assert_eq!(decode_time(3033), None);
        assert_eq!(decode_time(65535), None);
        assert_eq!(decode_time(1060), None);
    }
}
