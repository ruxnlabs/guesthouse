//! The login phase (RFC 7143, 6.3 and 13): who the initiator is, which target it wants, CHAP when
//! the target asks for it, and the values both sides work with afterwards.

use crate::pdu::{self, Bhs, from, to};
use crate::{Config, md5, text};
use std::io::{self, Read, Write};

/// How many commands past the next one the initiator may send before an answer.
pub const WINDOW: u32 = 64;
/// The most data the target takes in one unit, which it tells the initiator.
pub const OUR_SEGMENT: usize = 256 << 10;
const OUR_MAX_BURST: usize = 1 << 20;
const OUR_FIRST_BURST: usize = 256 << 10;
/// The most text a login may carry, over all its units.
const MOST_TEXT: usize = 64 << 10;
const TRANSIT: u8 = 0x80;
const CONTINUE: u8 = 0x40;
const SECURITY: u8 = 0;
const OPERATIONAL: u8 = 1;
const FULL_FEATURE: u8 = 3;
/// The one portal group this target has.
const PORTAL_GROUP: &str = "1";
/// The session's handle the target gives the initiator once it's logged in.
const TSIH: u16 = 1;

/// Login status: class in the high byte, detail in the low.
const AUTH_FAILED: u16 = 0x0201;
const NOT_FOUND: u16 = 0x0203;
const MISSING_PARAMETER: u16 = 0x0207;
const SESSION_TYPE: u16 = 0x0209;
const INVALID_DURING_LOGIN: u16 = 0x020B;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Normal,
    /// A session only to ask which targets there are.
    Discovery,
}

/// What both sides agreed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    /// The most data the initiator takes in one unit.
    pub their_segment: usize,
    pub max_burst: usize,
    pub first_burst: usize,
    pub immediate_data: bool,
}

impl Default for Params {
    /// The values RFC 7143 gives a key nobody says.
    fn default() -> Params {
        Params { their_segment: 8192, max_burst: 256 << 10, first_burst: 64 << 10, immediate_data: true }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub kind: Kind,
    pub params: Params,
    pub initiator: String,
    pub stat_sn: u32,
    pub exp_cmd_sn: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Ready(Login),
    Refused(String),
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Auth {
    Start,
    ChapOffered,
    Challenged { id: u8, challenge: [u8; 16] },
    Done,
}

/// Runs the login on a new connection, answering each unit, until the initiator is in the full
/// feature phase, is refused, or goes.
pub fn login(reader: &mut impl Read, writer: &mut impl Write, config: &Config) -> io::Result<Outcome> {
    let mut auth = Auth::Start;
    let mut kind = Kind::Normal;
    let mut initiator: Option<String> = None;
    let mut params = Params::default();
    let mut declared = false;
    let mut stat_sn: u32 = 1;
    let mut exp_cmd_sn = 0;
    let mut pending = Vec::new();
    loop {
        let Some(request) = pdu::read_header(reader)? else { return Ok(Outcome::Closed) };
        if request.opcode() != from::LOGIN || pending.len() + request.data_len() > MOST_TEXT {
            return Ok(Outcome::Refused(format!("a unit of opcode {:#04x} during login", request.opcode())));
        }
        let mut data = vec![0; request.data_len()];
        pdu::read_data(reader, &mut data)?;
        pending.extend(data);
        let flags = request.flags();
        let stage = (flags >> 2) & 3;
        if initiator.is_none() {
            exp_cmd_sn = request.u32_at(24);
        }
        let answer = |flags: u8, status: u16, tsih: Option<u16>, stat_sn: u32| {
            let mut bhs = Bhs::new(to::LOGIN_RESPONSE);
            bhs.set_flags(flags).set_bytes(8, request.bytes(8, 6)).set_itt(request.itt());
            let tsih = tsih.map(u16::to_be_bytes);
            bhs.set_bytes(14, tsih.as_ref().map_or(request.bytes(14, 2), |tsih| &tsih[..]));
            bhs.set_u32(24, stat_sn).set_u32(28, exp_cmd_sn).set_u32(32, exp_cmd_sn.wrapping_add(WINDOW - 1));
            bhs.set_byte(36, (status >> 8) as u8).set_byte(37, status as u8);
            bhs
        };
        if flags & CONTINUE != 0 {
            pdu::write(writer, answer(stage << 2, 0, None, stat_sn), &[])?;
            writer.flush()?;
            stat_sn = stat_sn.wrapping_add(1);
            continue;
        }
        let keys = text::parse(&std::mem::take(&mut pending));
        let mut reply = Vec::new();
        let mut refuse = |status: u16, why: String| -> io::Result<Outcome> {
            pdu::write(writer, answer(stage << 2, status, None, stat_sn), &[])?;
            writer.flush()?;
            Ok(Outcome::Refused(why))
        };
        if initiator.is_none() {
            let Some(name) = text::get(&keys, "InitiatorName") else {
                return refuse(MISSING_PARAMETER, "no InitiatorName".into());
            };
            initiator = Some(name.to_owned());
            kind = match text::get(&keys, "SessionType").unwrap_or("Normal") {
                "Normal" => Kind::Normal,
                "Discovery" => Kind::Discovery,
                other => return refuse(SESSION_TYPE, format!("session type {other}")),
            };
            if kind == Kind::Normal {
                match text::get(&keys, "TargetName") {
                    Some(name) if name == config.target_name => {}
                    other => return refuse(NOT_FOUND, format!("target {other:?}")),
                }
                reply.push(pair("TargetPortalGroupTag", PORTAL_GROUP));
            }
        }
        let need_chap = config.chap.is_some() && kind == Kind::Normal;
        match stage {
            SECURITY => {
                if let Err(why) = security(&keys, config, need_chap, &mut auth, &mut reply) {
                    return refuse(AUTH_FAILED, why);
                }
            }
            OPERATIONAL => {
                if auth != Auth::Done {
                    if need_chap {
                        return refuse(AUTH_FAILED, "no CHAP before negotiation".into());
                    }
                    auth = Auth::Done;
                }
                operational(&keys, &mut params, &mut reply);
                if !declared {
                    reply.push(pair("MaxRecvDataSegmentLength", &OUR_SEGMENT.to_string()));
                    declared = true;
                }
            }
            _ => return refuse(INVALID_DURING_LOGIN, format!("login stage {stage}")),
        }
        let next = flags & 3;
        let goes = flags & TRANSIT != 0
            && auth == Auth::Done
            && next > stage
            && (next == OPERATIONAL || next == FULL_FEATURE);
        let done = goes && next == FULL_FEATURE;
        let flags = if goes { TRANSIT | (stage << 2) | next } else { stage << 2 };
        let tsih = done.then_some(TSIH);
        pdu::write(writer, answer(flags, 0, tsih, stat_sn), &text::encode(&reply))?;
        writer.flush()?;
        stat_sn = stat_sn.wrapping_add(1);
        if done {
            let initiator = initiator.unwrap_or_default();
            return Ok(Outcome::Ready(Login { kind, params, initiator, stat_sn, exp_cmd_sn }));
        }
    }
}

fn pair(key: &str, value: &str) -> (String, String) {
    (key.to_owned(), value.to_owned())
}

/// One security unit's keys: the method, then CHAP's algorithm, challenge and response.
fn security(
    keys: &[(String, String)],
    config: &Config,
    need_chap: bool,
    auth: &mut Auth,
    reply: &mut Vec<(String, String)>,
) -> Result<(), String> {
    if let Some(offered) = text::get(keys, "AuthMethod") {
        let offered: Vec<&str> = offered.split(',').collect();
        if need_chap || (!offered.contains(&"None") && config.chap.is_some()) {
            if !offered.contains(&"CHAP") {
                return Err(format!("CHAP not offered: {offered:?}"));
            }
            reply.push(pair("AuthMethod", "CHAP"));
            *auth = Auth::ChapOffered;
        } else if offered.contains(&"None") {
            reply.push(pair("AuthMethod", "None"));
            *auth = Auth::Done;
        } else {
            return Err(format!("no method to agree on: {offered:?}"));
        }
    }
    if let Some(algorithms) = text::get(keys, "CHAP_A") {
        if *auth != Auth::ChapOffered || !algorithms.split(',').any(|algorithm| algorithm == "5") {
            return Err(format!("CHAP_A={algorithms}"));
        }
        let (mut id, mut challenge) = ([0u8; 1], [0u8; 16]);
        (config.random)(&mut id);
        (config.random)(&mut challenge);
        let id = id[0];
        reply.push(pair("CHAP_A", "5"));
        reply.push(pair("CHAP_I", &id.to_string()));
        reply.push(pair("CHAP_C", &text::hex(&challenge)));
        *auth = Auth::Challenged { id, challenge };
    }
    if let (Some(name), Some(response)) = (text::get(keys, "CHAP_N"), text::get(keys, "CHAP_R")) {
        let Auth::Challenged { id, challenge } = auth.clone() else { return Err("CHAP_R unasked".into()) };
        let Some(chap) = &config.chap else { return Err("CHAP_R with no secret".into()) };
        if text::get(keys, "CHAP_I").is_some() || text::get(keys, "CHAP_C").is_some() {
            return Err("mutual CHAP".into());
        }
        let mut message = vec![id];
        message.extend(&chap.secret);
        message.extend(challenge);
        if name != chap.user || text::binary(response).as_deref() != Some(&md5::digest(&message)[..]) {
            return Err(format!("CHAP response from {name} doesn't match"));
        }
        *auth = Auth::Done;
    }
    if *auth == Auth::Start && !need_chap && text::get(keys, "AuthMethod").is_none() {
        *auth = Auth::Done;
    }
    Ok(())
}

fn number(value: &str) -> Option<usize> {
    value.parse().ok()
}

/// The operational keys, each answered as RFC 7143 section 13 has its value chosen.
fn operational(keys: &[(String, String)], params: &mut Params, reply: &mut Vec<(String, String)>) {
    for (key, value) in keys {
        let answer = match key.as_str() {
            "HeaderDigest" | "DataDigest" if value.split(',').any(|offer| offer == "None") => {
                "None".to_owned()
            }
            "HeaderDigest" | "DataDigest" => "Reject".to_owned(),
            "MaxConnections" | "MaxOutstandingR2T" => "1".to_owned(),
            "InitialR2T" | "DataPDUInOrder" | "DataSequenceInOrder" => "Yes".to_owned(),
            "ImmediateData" => {
                params.immediate_data = value == "Yes";
                value.clone()
            }
            "MaxBurstLength" | "FirstBurstLength" => {
                let ours = if key == "MaxBurstLength" { OUR_MAX_BURST } else { OUR_FIRST_BURST };
                let chosen = number(value).unwrap_or(ours).clamp(512, ours);
                if key == "MaxBurstLength" {
                    params.max_burst = chosen
                } else {
                    params.first_burst = chosen
                }
                chosen.to_string()
            }
            "MaxRecvDataSegmentLength" => {
                params.their_segment = number(value).unwrap_or(8192).clamp(512, (1 << 24) - 1);
                continue;
            }
            "DefaultTime2Wait" => value.clone(),
            "DefaultTime2Retain" | "ErrorRecoveryLevel" => "0".to_owned(),
            "IFMarker" | "OFMarker" => "No".to_owned(),
            "IFMarkInt" | "OFMarkInt" => "Irrelevant".to_owned(),
            "InitiatorName" | "InitiatorAlias" | "SessionType" | "TargetName" | "AuthMethod" => continue,
            _ => "NotUnderstood".to_owned(),
        };
        reply.push((key.clone(), answer));
    }
    // FirstBurstLength can't exceed MaxBurstLength.
    params.first_burst = params.first_burst.min(params.max_burst);
}
