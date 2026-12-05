//! The full feature phase: SCSI commands and their data, one at a time in the order they came,
//! with whatever else arrives while a write's data is still coming kept for after it.

use crate::buffer::Aligned;
use crate::login::{Kind, Login, OUR_SEGMENT, Params, WINDOW};
use crate::pdu::{self, Bhs, FINAL, NO_TAG, from, to};
use crate::scsi::{self, Command, DiskInfo, Sense};
use crate::{BlockDevice, BlockError, Config, Ended, text};
use std::collections::VecDeque;
use std::io::{self, Read, Write};

const STATUS_GOOD: u8 = 0x00;
const STATUS_CHECK: u8 = 0x02;
/// Data-In's status bit, and the underflow and overflow bits it shares with the SCSI response.
const HAS_STATUS: u8 = 0x01;
const UNDERFLOW: u8 = 0x02;
const OVERFLOW: u8 = 0x04;
const REJECT_PROTOCOL: u8 = 0x04;
const REJECT_UNSUPPORTED: u8 = 0x05;

/// A unit read off the stream, with its data.
type Unit = (Bhs, Vec<u8>);

pub struct Session<'a, R, W, D: ?Sized> {
    reader: R,
    writer: W,
    device: &'a D,
    config: &'a Config,
    info: DiskInfo,
    kind: Kind,
    params: Params,
    stat_sn: u32,
    exp_cmd_sn: u32,
    kept: VecDeque<Unit>,
    buffer: Aligned,
    next_ttt: u32,
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.to_owned())
}

impl<'a, R: Read, W: Write, D: BlockDevice + ?Sized> Session<'a, R, W, D> {
    pub fn new(
        reader: R,
        writer: W,
        device: &'a D,
        config: &'a Config,
        login: Login,
    ) -> Session<'a, R, W, D> {
        let info = DiskInfo {
            block_size: device.block_size(),
            blocks: device.blocks(),
            physical_exponent: device.physical_exponent(),
            serial: config.serial.clone(),
            id: config.id,
        };
        Session {
            reader,
            writer,
            device,
            config,
            info,
            kind: login.kind,
            params: login.params,
            stat_sn: login.stat_sn,
            exp_cmd_sn: login.exp_cmd_sn,
            kept: VecDeque::new(),
            buffer: Aligned::new(),
            next_ttt: 0,
        }
    }

    pub fn run(&mut self) -> io::Result<Ended> {
        loop {
            let Some((bhs, data)) = self.next()? else { return Ok(Ended::Closed) };
            match bhs.opcode() {
                from::SCSI_COMMAND if self.kind == Kind::Normal => self.command(bhs, data)?,
                from::SCSI_COMMAND => self.reject(&bhs, REJECT_PROTOCOL)?,
                from::NOP_OUT => self.nop(bhs, data)?,
                from::TASK => self.task(bhs)?,
                from::TEXT => self.text(bhs, &data)?,
                from::LOGOUT => {
                    self.take_cmd_sn(&bhs);
                    let mut answer = Bhs::new(to::LOGOUT_RESPONSE);
                    answer.set_flags(FINAL).set_itt(bhs.itt());
                    self.send(answer, &[], true)?;
                    return Ok(Ended::LoggedOut);
                }
                // A write's data after the write was given up on.
                from::DATA_OUT => {}
                _ => self.reject(&bhs, REJECT_UNSUPPORTED)?,
            }
            self.writer.flush()?;
        }
    }

    /// The next unit: one kept from during a write first, then the stream's.
    fn next(&mut self) -> io::Result<Option<Unit>> {
        if let Some(unit) = self.kept.pop_front() {
            return Ok(Some(unit));
        }
        self.read_unit()
    }

    fn read_unit(&mut self) -> io::Result<Option<Unit>> {
        let Some(bhs) = pdu::read_header(&mut self.reader)? else { return Ok(None) };
        if bhs.data_len() > OUR_SEGMENT {
            return Err(invalid("a data segment longer than the target takes"));
        }
        let mut data = vec![0; bhs.data_len()];
        pdu::read_data(&mut self.reader, &mut data)?;
        Ok(Some((bhs, data)))
    }

    fn take_cmd_sn(&mut self, bhs: &Bhs) {
        if !bhs.immediate() {
            self.exp_cmd_sn = bhs.u32_at(24).wrapping_add(1);
        }
    }

    /// Sends `bhs` with the sequence numbers filled in: the next status number when `status`.
    fn send(&mut self, mut bhs: Bhs, data: &[u8], status: bool) -> io::Result<()> {
        if status {
            bhs.set_u32(24, self.stat_sn);
            self.stat_sn = self.stat_sn.wrapping_add(1);
        }
        bhs.set_u32(28, self.exp_cmd_sn).set_u32(32, self.exp_cmd_sn.wrapping_add(WINDOW - 1));
        pdu::write(&mut self.writer, bhs, data)
    }

    fn reject(&mut self, rejected: &Bhs, reason: u8) -> io::Result<()> {
        let mut answer = Bhs::new(to::REJECT);
        answer.set_flags(FINAL).set_byte(2, reason).set_itt(NO_TAG);
        self.send(answer, &rejected.0, true)
    }

    fn nop(&mut self, bhs: Bhs, data: Vec<u8>) -> io::Result<()> {
        self.take_cmd_sn(&bhs);
        if bhs.itt() == NO_TAG {
            return Ok(());
        }
        let mut answer = Bhs::new(to::NOP_IN);
        answer.set_flags(FINAL).set_bytes(8, bhs.bytes(8, 8)).set_itt(bhs.itt()).set_u32(20, NO_TAG);
        let echoed = data.len().min(self.params.their_segment);
        self.send(answer, &data[..echoed], true)
    }

    /// Task management. Commands are done one at a time, so one being aborted is done or still
    /// kept; a kept one goes. Every function is answered as done.
    fn task(&mut self, bhs: Bhs) -> io::Result<()> {
        self.take_cmd_sn(&bhs);
        let function = bhs.flags() & 0x7F;
        let response = match function {
            1 => {
                let tag = bhs.u32_at(20);
                self.kept.retain(|(kept, _)| !(kept.opcode() == from::SCSI_COMMAND && kept.itt() == tag));
                0
            }
            2..=7 => {
                self.kept.retain(|(kept, _)| kept.opcode() != from::SCSI_COMMAND);
                0
            }
            // Task reassignment needs error recovery level 2.
            8 => 4,
            _ => 5,
        };
        let mut answer = Bhs::new(to::TASK_RESPONSE);
        answer.set_flags(FINAL).set_byte(2, response).set_itt(bhs.itt());
        self.send(answer, &[], true)
    }

    /// Text: only SendTargets is answered, with this target and where it is.
    fn text(&mut self, bhs: Bhs, data: &[u8]) -> io::Result<()> {
        self.take_cmd_sn(&bhs);
        let keys = text::parse(data);
        let mut reply = Vec::new();
        if let Some(wanted) = text::get(&keys, "SendTargets")
            && (wanted == "All" || wanted == self.config.target_name || wanted.is_empty())
        {
            reply.push(("TargetName".to_owned(), self.config.target_name.clone()));
            reply.push(("TargetAddress".to_owned(), format!("{},1", self.config.address)));
        }
        let mut answer = Bhs::new(to::TEXT_RESPONSE);
        answer.set_flags(FINAL).set_bytes(8, bhs.bytes(8, 8)).set_itt(bhs.itt()).set_u32(20, NO_TAG);
        self.send(answer, &text::encode(&reply), true)
    }

    fn command(&mut self, bhs: Bhs, immediate: Vec<u8>) -> io::Result<()> {
        self.take_cmd_sn(&bhs);
        let itt = bhs.itt();
        let expected = bhs.u32_at(20) as usize;
        if bhs.bytes(8, 8) != [0u8; 8] {
            return self.respond(itt, expected, 0, Err(scsi::LUN_NOT_SUPPORTED), 0);
        }
        let cdb: [u8; 16] = bhs.bytes(32, 16).try_into().unwrap_or_default();
        let block = self.info.block_size as usize;
        let mut buffer = std::mem::replace(&mut self.buffer, Aligned::new());
        let done = match scsi::decode(&cdb, &self.info) {
            Command::Reply(data) => self.data_in(itt, expected, &data),
            Command::Read { lba, blocks } => {
                let data = buffer.get(blocks as usize * block);
                match self.device.read(lba, data) {
                    Ok(()) => self.data_in(itt, expected, data),
                    Err(error) => self.respond(itt, expected, 0, Err(sense(error, scsi::READ_ERROR)), 0),
                }
            }
            Command::Write { lba, blocks } => {
                let length = blocks as usize * block;
                if expected < length {
                    self.respond(itt, expected, 0, Err(scsi::INVALID_FIELD), 0)
                } else {
                    let data = buffer.get(length);
                    let r2ts = self.receive(itt, &immediate, data)?;
                    let written =
                        self.device.write(lba, data).map_err(|error| sense(error, scsi::WRITE_ERROR));
                    self.respond(itt, expected, length, written, r2ts)
                }
            }
            Command::Discard => {
                let data = buffer.get(expected);
                let r2ts = self.receive(itt, &immediate, data)?;
                self.respond(itt, expected, expected, Ok(()), r2ts)
            }
            Command::Flush => {
                let flushed = self.device.flush().map_err(|error| sense(error, scsi::WRITE_ERROR));
                self.respond(itt, expected, 0, flushed, 0)
            }
            Command::Good => self.respond(itt, expected, 0, Ok(()), 0),
            Command::Check(sense) => self.respond(itt, expected, 0, Err(sense), 0),
        };
        self.buffer = buffer;
        done
    }

    /// Sends `data`, cut to what the initiator expects, in units it takes, the last with GOOD.
    fn data_in(&mut self, itt: u32, expected: usize, data: &[u8]) -> io::Result<()> {
        let length = data.len().min(expected);
        if length == 0 {
            return self.respond(itt, expected, data.len(), Ok(()), 0);
        }
        let (residual_flag, residual) = residual(expected, data.len());
        let unit = self.params.their_segment;
        let burst = self.params.max_burst;
        let mut offset = 0;
        let mut data_sn = 0u32;
        while offset < length {
            let size = unit.min(length - offset).min(burst - offset % burst);
            let last = offset + size == length;
            let mut bhs = Bhs::new(to::DATA_IN);
            let ends_burst = (offset + size).is_multiple_of(burst);
            let flags = if last {
                FINAL | HAS_STATUS | residual_flag
            } else if ends_burst {
                FINAL
            } else {
                0
            };
            bhs.set_flags(flags).set_itt(itt).set_u32(20, NO_TAG);
            bhs.set_u32(36, data_sn).set_u32(40, offset as u32);
            if last {
                bhs.set_byte(3, STATUS_GOOD).set_u32(44, residual);
            }
            self.send(bhs, &data[offset..offset + size], last)?;
            offset += size;
            data_sn += 1;
        }
        Ok(())
    }

    /// A SCSI response: GOOD, or CHECK CONDITION with `sense`. `moved` is how much data the
    /// command carried, against the `expected` length, and `r2ts` how many R2Ts asked for it.
    fn respond(
        &mut self,
        itt: u32,
        expected: usize,
        moved: usize,
        result: Result<(), Sense>,
        r2ts: u32,
    ) -> io::Result<()> {
        let mut bhs = Bhs::new(to::SCSI_RESPONSE);
        let (flag, residual) = residual(expected, moved);
        bhs.set_flags(FINAL | flag).set_itt(itt).set_u32(36, r2ts).set_u32(44, residual);
        let data = match result {
            Ok(()) => Vec::new(),
            Err(sense) => {
                bhs.set_byte(3, STATUS_CHECK);
                let mut data = (18u16).to_be_bytes().to_vec();
                data.extend(sense.bytes());
                data
            }
        };
        self.send(bhs, &data, true)
    }

    /// Takes a write's data into `into`: what came with the command, then the rest by R2T, a
    /// burst at a time. Units that come meanwhile are kept for after. Returns how many R2Ts it sent.
    fn receive(&mut self, itt: u32, immediate: &[u8], into: &mut [u8]) -> io::Result<u32> {
        if immediate.len() > into.len() {
            return Err(invalid("more immediate data than the command moves"));
        }
        into[..immediate.len()].copy_from_slice(immediate);
        let mut received = immediate.len();
        let mut r2ts = 0u32;
        while received < into.len() {
            let wanted = self.params.max_burst.min(into.len() - received);
            let ttt = self.next_ttt;
            self.next_ttt = self.next_ttt.wrapping_add(1) % NO_TAG;
            let mut r2t = Bhs::new(to::R2T);
            r2t.set_flags(FINAL).set_itt(itt).set_u32(20, ttt).set_u32(24, self.stat_sn);
            r2t.set_u32(36, r2ts).set_u32(40, received as u32).set_u32(44, wanted as u32);
            self.send(r2t, &[], false)?;
            self.writer.flush()?;
            r2ts += 1;
            let mut got = 0;
            loop {
                let Some(bhs) = pdu::read_header(&mut self.reader)? else {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                };
                let length = bhs.data_len();
                if bhs.opcode() != from::DATA_OUT || bhs.u32_at(20) != ttt {
                    if bhs.opcode() == from::DATA_OUT || length > OUR_SEGMENT {
                        pdu::skip(&mut self.reader, length + pdu::padding(length))?;
                    } else {
                        let mut data = vec![0; length];
                        pdu::read_data(&mut self.reader, &mut data)?;
                        self.kept.push_back((bhs, data));
                    }
                    continue;
                }
                let offset = bhs.u32_at(40) as usize;
                if offset < received || offset + length > received + wanted {
                    return Err(invalid("Data-Out outside the burst asked for"));
                }
                pdu::read_data(&mut self.reader, &mut into[offset..offset + length])?;
                got += length;
                if bhs.flags() & FINAL != 0 {
                    break;
                }
            }
            if got != wanted {
                return Err(invalid("a burst shorter than asked for"));
            }
            received += got;
        }
        Ok(r2ts)
    }
}

/// The residual flag and count for a command expecting `expected` bytes that has `actual`.
fn residual(expected: usize, actual: usize) -> (u8, u32) {
    match expected.cmp(&actual) {
        std::cmp::Ordering::Greater => (UNDERFLOW, (expected - actual) as u32),
        std::cmp::Ordering::Less => (OVERFLOW, (actual - expected) as u32),
        std::cmp::Ordering::Equal => (0, 0),
    }
}

fn sense(error: BlockError, failed: Sense) -> Sense {
    match error {
        BlockError::OutOfRange => scsi::LBA_OUT_OF_RANGE,
        BlockError::Refused => scsi::WRITE_PROTECTED,
        BlockError::Failed(_) => failed,
    }
}
