use std::{collections::BTreeSet, io};

use serde::{Deserialize, Serialize};

use crate::{model::Ports, scenario::Scenario};

pub(crate) const MAX_PROFILES: usize = 16;
const MAX_UDP_PAYLOAD: u16 = 1472;
const DNS_SOURCE_PORT: u16 = 41000;
const TRUNCATED_DNS_HEADER: &[u8] = &[0x12, 0x34, 0x01, 0x00, 0x00];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PacketProfile {
    pub share: u32,
    pub message: Message,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Template {
    StandardMessage,
    ProtocolErrorResponse,
    OfflineInvalidSample,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum RecordType {
    A,
    #[serde(rename = "AAAA")]
    Aaaa,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "protocol", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    Dns {
        template: Template,
        query_name: String,
        record_type: RecordType,
        destination_port: u16,
    },
    Udp {
        source_port: u16,
        destination_port: u16,
        payload_size: u16,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SampleResult {
    pub profile: String,
    pub received: u64,
    pub expected: Validation,
    pub actual: Validation,
    pub reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum Validation {
    Accepted,
    Rejected,
}

impl Message {
    pub fn template(&self) -> Template {
        match self {
            Self::Dns { template, .. } => *template,
            Self::Udp { .. } => Template::StandardMessage,
        }
    }

    pub(crate) fn ports(&self, index: usize) -> (u16, u16) {
        match *self {
            Self::Dns {
                destination_port, ..
            } => (DNS_SOURCE_PORT + index as u16, destination_port),
            Self::Udp {
                source_port,
                destination_port,
                ..
            } => (source_port, destination_port),
        }
    }

    fn check_fields(&self) -> io::Result<()> {
        let (source, destination) = self.ports(0);
        if source == 0 || destination == 0 {
            return Err(invalid("Ports must be between 1 and 65535."));
        }
        match self {
            Self::Dns { query_name, .. } if !valid_query_name(query_name) => {
                Err(invalid("Enter a valid DNS query name."))
            }
            Self::Udp { payload_size, .. } if *payload_size > MAX_UDP_PAYLOAD => Err(invalid(
                "UDP payload size must be between 0 and 1472 bytes.",
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn bytes(&self, ordinal: u64, seed: u64) -> Vec<u8> {
        match self {
            Self::Dns {
                template,
                query_name,
                record_type,
                ..
            } => {
                let id = (ordinal ^ seed) as u16;
                let flags: u16 = if *template == Template::ProtocolErrorResponse {
                    0x8183
                } else {
                    0x0100
                };
                let mut packet = Vec::with_capacity(18 + query_name.len());
                packet.extend(id.to_be_bytes());
                packet.extend(flags.to_be_bytes());
                packet.extend([0, 1, 0, 0, 0, 0, 0, 0]);
                for label in dns_labels(query_name) {
                    packet.push(label.len() as u8);
                    packet.extend(label.bytes());
                }
                packet.extend([
                    0,
                    0,
                    if *record_type == RecordType::A { 1 } else { 28 },
                    0,
                    1,
                ]);
                packet
            }
            Self::Udp { payload_size, .. } => vec![0x41; usize::from(*payload_size)],
        }
    }

    pub(crate) fn validate(&self, bytes: &[u8]) -> Result<(), &'static str> {
        match self {
            Self::Dns {
                template,
                query_name,
                record_type,
                ..
            } => {
                if bytes.len() < 12 {
                    return Err("The DNS header ends before the required fields.");
                }
                let flags = u16::from_be_bytes([bytes[2], bytes[3]]);
                let response = *template == Template::ProtocolErrorResponse;
                if (flags & 0x8000 != 0) != response
                    || flags & 0x7800 != 0
                    || flags & 0xf != if response { 3 } else { 0 }
                    || bytes[4..12] != [0, 1, 0, 0, 0, 0, 0, 0]
                {
                    return Err("DNS flags or section counts do not match the template.");
                }
                let mut question = &bytes[12..];
                for label in dns_labels(query_name) {
                    let length = label.len();
                    if question.first() != Some(&(length as u8))
                        || !question
                            .get(1..=length)
                            .is_some_and(|wire| wire.eq_ignore_ascii_case(label.as_bytes()))
                    {
                        return Err(
                            "The DNS question name is incomplete or differs from the profile.",
                        );
                    }
                    question = &question[length + 1..];
                }
                let kind = if *record_type == RecordType::A { 1 } else { 28 };
                if question != [0, 0, kind, 0, 1] {
                    return Err(
                        "The DNS question must end with the configured record type and IN class.",
                    );
                }
            }
            Self::Udp { payload_size, .. } if bytes.len() != usize::from(*payload_size) => {
                return Err("The UDP payload length does not match the profile.");
            }
            Self::Udp { .. } => {}
        }
        Ok(())
    }

    pub(crate) fn validate_sample(&self, index: usize) -> SampleResult {
        let invalid_sample = self.template() == Template::OfflineInvalidSample;
        let result = if invalid_sample {
            self.validate(TRUNCATED_DNS_HEADER)
        } else {
            let generated = self.bytes(0, 0);
            self.validate(&generated)
        };
        SampleResult {
            profile: profile_name(index),
            received: 1,
            expected: if invalid_sample {
                Validation::Rejected
            } else {
                Validation::Accepted
            },
            actual: if result.is_ok() {
                Validation::Accepted
            } else {
                Validation::Rejected
            },
            reason: result.err().map(str::to_owned),
        }
    }
}

pub(crate) fn profile_name(index: usize) -> String {
    format!("Profile {}", index + 1)
}

pub(crate) fn check(profiles: &[PacketProfile], offline: bool) -> io::Result<()> {
    if profiles.len() > MAX_PROFILES {
        return Err(invalid("Too many packet profiles."));
    }
    if !offline
        && (profiles.iter().any(|p| !(1..=100).contains(&p.share))
            || profiles.iter().map(|p| p.share).sum::<u32>() != 100)
    {
        return Err(invalid("Traffic shares must be positive and total 100%."));
    }
    for profile in profiles {
        if profile.message.template() == Template::OfflineInvalidSample {
            if !offline {
                return Err(invalid("Offline samples cannot be sent."));
            }
        } else {
            profile.message.check_fields()?;
        }
    }
    Ok(())
}

pub(crate) fn apply(scenario: &mut Scenario, profiles: &[PacketProfile]) -> io::Result<()> {
    let base = scenario
        .profiles
        .first()
        .ok_or_else(|| invalid("Missing loopback profile."))?;
    base.udp().map_err(io::Error::other)?;
    let mut ports = BTreeSet::new();
    scenario.profiles = profiles
        .iter()
        .enumerate()
        .map(|(index, packet)| {
            let (source, destination) = packet.message.ports(index);
            if !ports.insert((source, destination)) {
                return Err(invalid(
                    "Each profile needs a distinct source and destination port pair.",
                ));
            }
            let mut profile = base.clone();
            profile.name = profile_name(index);
            profile.weight = packet.share;
            let flow = profile.flow.as_mut().expect("loopback profile has a flow");
            flow.ports.sport = Ports(source, source);
            flow.ports.dport = Ports(destination, destination);
            for label in &mut profile.labels {
                label.2 = flow.ports.dport;
            }
            Ok(profile)
        })
        .collect::<io::Result<_>>()?;
    Ok(())
}

fn dns_labels(name: &str) -> impl Iterator<Item = &str> {
    name.strip_suffix('.').unwrap_or(name).split('.')
}

fn valid_query_name(name: &str) -> bool {
    name.strip_suffix('.').unwrap_or(name).len() <= 253
        && dns_labels(name).all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
