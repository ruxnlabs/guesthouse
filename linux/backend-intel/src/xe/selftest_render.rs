use super::*;

impl<'a> Run<'a> {
    pub(super) fn guest_registers(&mut self) -> Step {
        let engine = plan::one_engine_per_class(&self.card.engines)
            .into_iter()
            .find(|engine| engine.class == Engine::RENDER);
        let Some(engine) = engine else {
            return Step::Skip("the card lists no render engine".into());
        };
        let Some(vm) = self.vm.filter(|_| self.host_low && self.batch_bound) else {
            return Step::Skip(
                "needs the address space, the low host pages and the batch buffer bound".into(),
            );
        };
        let writes = &guest_registers::RENDER_WRITES;
        let slot = |index: usize| REGISTERS_OFFSET + 8 * index as u64;
        let mut dwords = Vec::new();
        for (index, write) in writes.iter().enumerate() {
            dwords.extend(batch::store_register(write.register, HOST_LOW + slot(index)));
            dwords.extend(batch::load_register(write.register, write.value));
            dwords.extend(batch::store_register(write.register, HOST_LOW + slot(index) + 4));
        }
        dwords.push(batch::BATCH_END);
        let result = (|| -> Result<String, String> {
            let mut host = self.host.as_ref().ok_or("no host pages")?.map();
            let unread = guest_registers::UNREAD.to_le_bytes().repeat(2 * writes.len());
            if !host.write(slot(0), &unread) {
                return Err("the host pages hold no room for the reads".into());
            }
            self.write_batch(&dwords)?;
            let queue = self.run_batch(vm, engine, None)?;
            if !self.wait_done(RUN_PATIENCE)? {
                return Err(format!("the batch had not finished after {RUN_PATIENCE:?}"));
            }
            match self.xe.queue_banned(queue) {
                Ok(false) => {}
                Ok(true) => return Err("xe banned the queue: its job faulted or hung".into()),
                Err(error) => return Err(failed("asking whether the queue is banned", &error)),
            }
            self.close_queue(queue);
            let mut read = vec![0; unread.len()];
            if !host.read(slot(0), &mut read) {
                return Err("the reads could not be read back".into());
            }
            let dword =
                |at: usize| u32::from_le_bytes(read[4 * at..4 * at + 4].try_into().expect("four bytes"));
            let said: Vec<String> = writes
                .iter()
                .enumerate()
                .map(|(index, write)| describe(write, dword(2 * index), dword(2 * index + 1)))
                .collect();
            Ok(said.join(", "))
        })();
        result.into()
    }

    /// A render queue with its colour cache keyed by binding table and index, made as the guest's
    /// render queues are when this passes: a store and the fence, and a read of the register xe
    /// sets for such a queue. A register a batch can't read is no failure, as many can't be; one
    /// that reads without the bit is. The record tells the guest's driver the cache is keyed so
    /// only when this passed: see [`Summary::cache_keyed`].
    pub(super) fn cache_keying(&mut self) -> Step {
        if !self.card.config.offers_cache_keying() {
            return Step::Skip("this kernel's xe doesn't offer it; Linux v7.1 and later do".into());
        }
        let engine = plan::one_engine_per_class(&self.card.engines)
            .into_iter()
            .find(|engine| engine.class == Engine::RENDER);
        let Some(engine) = engine else {
            return Step::Skip("the card lists no render engine".into());
        };
        let (Some(vm), Some(fence_at), true, true) =
            (self.vm, self.fence_address(), self.host_low, self.batch_bound)
        else {
            return Step::Skip(
                "needs the address space, the low host pages and the batch buffer bound".into(),
            );
        };
        let mark = STORE_MARK | 0x4B;
        let fence_value = FENCE_MARK | 0x4B;
        let mut dwords = batch::store_qword(HOST_LOW + KEYING_OFFSET, mark).to_vec();
        dwords.extend(batch::store_register(COMMON_SLICE_CHICKEN3, HOST_LOW + KEYING_REGISTER_OFFSET));
        dwords.push(batch::BATCH_END);
        let result = (|| -> Result<String, String> {
            let mut host = self.host.as_ref().ok_or("no host pages")?.map();
            let blank = [[0; 8].as_slice(), &guest_registers::UNREAD.to_le_bytes()].concat();
            if !host.write(KEYING_OFFSET, &blank) {
                return Err("the host pages hold no room for the store".into());
            }
            self.write_batch(&dwords)?;
            let queue = self.run_batch_keyed(
                vm,
                engine,
                Some((fence_at, fence_value)),
                Keying::BindingTableAndIndex,
            )?;
            if !self.wait_done(RUN_PATIENCE)? {
                return Err(format!("the batch had not finished after {RUN_PATIENCE:?}"));
            }
            match self.xe.queue_banned(queue) {
                Ok(false) => {}
                Ok(true) => return Err("xe banned the queue: its job faulted or hung".into()),
                Err(error) => return Err(failed("asking whether the queue is banned", &error)),
            }
            self.close_queue(queue);
            let fence = read_qword(&host, FENCE_OFFSET);
            if fence != Some(fence_value) {
                return Err(format!(
                    "the card did not write the fence: {:#x} where {fence_value:#x} was expected",
                    fence.unwrap_or(0)
                ));
            }
            let stored = read_qword(&host, KEYING_OFFSET);
            if stored != Some(mark) {
                return Err(format!("the store did not land: read {:#x}", stored.unwrap_or(0)));
            }
            let mut read = [0; 4];
            if !host.read(KEYING_REGISTER_OFFSET, &mut read) {
                return Err("the register read could not be read back".into());
            }
            let register = u32::from_le_bytes(read);
            if register == guest_registers::UNREAD {
                Ok(format!("{COMMON_SLICE_CHICKEN3:#x} can't be read from a batch, so its bit isn't seen"))
            } else if register & STATE_CACHE_PERF_FIX_OFF != 0 {
                Ok(format!("{COMMON_SLICE_CHICKEN3:#x} reads {register:#x}, with the bit set"))
            } else {
                // A batch's read of such a register isn't to be trusted on every card: one xe sets
                // in every render context reads as zero this way on Battlemage. xe took the
                // property and the queue ran, which is what the choice rests on.
                Ok(format!(
                    "{COMMON_SLICE_CHICKEN3:#x} reads {register:#x} from a batch, without the bit; xe took \
                     the property and the queue ran"
                ))
            }
        })();
        if result.is_ok() {
            self.summary.cache_keyed = true;
        }
        result.into()
    }
}

/// One write as the self-test prints it: the register, what was written, what became of it, and
/// what it read before and after when it could be read.
fn describe(write: &GuestWrite, before: u32, after: u32) -> String {
    let outcome = write.outcome(before, after);
    let (register, value) = (write.register, write.value);
    match outcome {
        guest_registers::Outcome::Unreadable => format!("{register:#x}={value:#x} {outcome}"),
        _ => format!("{register:#x}={value:#x} {outcome} ({before:#x} to {after:#x})"),
    }
}
