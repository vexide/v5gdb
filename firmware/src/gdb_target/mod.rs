#![allow(clippy::missing_safety_doc)]

use gdbstub::{
    common::Signal,
    stub::MultiThreadStopReason,
    target::{
        Target, TargetError, TargetResult,
        ext::{
            base::{
                BaseOps,
                single_register_access::SingleRegisterAccessOps,
                singlethread::{SingleThreadBase, SingleThreadResumeOps},
            },
            breakpoints::BreakpointsOps,
            host_io::HostIoErrno,
            memory_map::{MemoryMap, MemoryMapOps},
            monitor_cmd::MonitorCmdOps,
        },
    },
};
use spin::Once;
use zynq7000::devcfg;

use crate::{
    SchedulerAction,
    cpu::{CpuMode, debug::DebugEventReason, instruction::Instruction},
    exceptions::{self, DebugEventContext},
    gdb_target::{
        arch::{ArmBreakpointKind, ArmV7},
        breakpoint::{
            BreakpointError,
            hardware::{HwBreakpointManager, Specificity},
            software::SwBreakpoint,
        },
        error::FatalError,
        resume::ResumeActions,
    },
    logging,
    sys::{DebuggerSystem, System},
};

pub mod arch;
pub mod breakpoint;
pub mod error;
pub mod memory;
pub mod monitor;
pub mod resume;
pub mod single_register_access;
pub mod thread;

/// A fixed address that never matches real code.
const ASYNC_HALT_SENTINEL: u32 = 0xFFFF_FFFC;

/// Why execution stopped at the current PC.
///
/// Helps determine what stop reason to send to GDB and how to set up the debug console.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum StopReason {
    /// A hardware breakpoint was triggered, or a single-step was completed.
    HardwareBreak,
    /// A `bkpt` instruction managed by v5gdb was triggered.
    TrackedSoftwareBreak { id: usize },
    /// A `bkpt` instruction hard-coded in the program source code was triggered.
    UntrackedSoftwareBreak,
    /// The host asynchronously requested a halt while the program was running.
    ///
    /// This can happen if the user presses Ctrl-C in GDB to pause the program.
    Interrupt,
    /// GDB asked us to resume the program, but we were unable to do so.
    ResumeFailed,
    /// The program stopped for some other reason.
    ///
    /// It's probably only possible for this to be a watchpoint since most other debug events (like
    /// halt request and OS Unlock) are only ever halting.
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SingleStepRequest {
    /// The address of the instruction that is being stepped over.
    pub target_addr: u32,
    pub kind: ArmBreakpointKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Breakpoint {
    pub addr: u32,
    pub is_thumb: bool,
    pub is_hardware: bool,
}

/// Tracks the lifecycle of the debug monitor.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum MonitorStatus {
    /// The program is paused and the monitor is running.
    Active,
    /// The program is paused immediately prior to exiting and the monitor intends to disconnect
    /// the GDB client.
    Exiting,
    /// The program will be resumed shortly.
    ResumingProgram,
}

/// Receives callbacks from `gdbstub` and keeps track of state required to drive the debugger.
pub struct V5Target {
    /// The working copy of the CPU state, initialized by capturing the state of the program
    /// when it hit the most recent breakpoint.
    ///
    /// Note that updating these fields will cause the debugger to apply those changes to the
    /// program state upon resume.
    exception_ctx: DebugEventContext,
    pub monitor_status: MonitorStatus,

    /// Why the most recent debugger entry occurred.
    stop_reason: StopReason,

    /// Indicates whether software breakpoints are temporarily disabled.
    ///
    /// If true, enabling new software breakpoints will be delayed until breakpoints are unpaused.
    breaks_paused: bool,
    /// The list of software breakpoints.
    breaks: [Option<SwBreakpoint>; 16],

    hw_manager: HwBreakpointManager,
    /// Tracks whether the hardware breakpoint manager should be re-locked when exiting a
    /// breakpoint.
    original_hw_lock_state: bool,
    /// The GIC priority mask from before the breakpoint, restored when exiting the breakpoint.
    original_priority_mask: u8,

    /// If set, breakpoints are being used to single step. Report any hardware breaks as single
    /// steps instead of normal breakpoints.
    single_step_request: Option<SingleStepRequest>,
    /// If set, the client requests that we do not unpause the scheduler when resuming.
    force_scheduler_suspend: bool,
    /// Tracks whether the debugger has suspended the scheduler.
    scheduler_suspended_by_debugger: bool,
    resume: ResumeActions,

    /// If set, the next instruction executed in user code will trigger entry into the debug
    /// monitor and be reported to GDB as SIGINT.
    interrupt_pending: bool,
    pub stop_motors_on_break: bool,
}

impl V5Target {
    #[must_use]
    pub fn new(devcfg: &mut devcfg::MmioRegisters<'_>) -> Self {
        Self {
            exception_ctx: DebugEventContext::default(),
            monitor_status: MonitorStatus::ResumingProgram,
            stop_reason: StopReason::Other,
            breaks_paused: false,
            breaks: [None; _],
            single_step_request: None,
            force_scheduler_suspend: false,
            scheduler_suspended_by_debugger: false,
            resume: ResumeActions::default(),
            interrupt_pending: false,
            original_hw_lock_state: false,
            original_priority_mask: exceptions::PERMISSIVE_PRIORITY_MASK,
            hw_manager: HwBreakpointManager::setup(devcfg),
            stop_motors_on_break: false,
        }
    }

    /// Activate the debugger after a breakpoint is triggered.
    pub fn enter_breakpoint(&mut self, ctx: &mut DebugEventContext) -> StopReason {
        // Pause breakpoints before allowing unpredictable control flow (by interrupts).
        self.original_hw_lock_state = self.hw_manager.locked();
        self.hw_manager.set_locked(false);
        self.set_breakpoints_ignored(true);

        // We re-enable interrupts after the abort (so that serial works) but prevent the RTOS from
        // preempting us - when the debugger is active, the system should appear paused. If we left
        // interrupts off, the system timer would never tick and thus serial wouldn't be flushed
        // when we call vexTasksRun.

        // If we're handling a single-step completion, the scheduler is already disabled from when
        // the step was initiated (previous debug session), so there's no need to do that again.
        if !self.scheduler_suspended_by_debugger {
            System::suspend_preemption();
            self.scheduler_suspended_by_debugger = true;
        }
        // User IRQ handlers tend to mess with CPU state in ways that are incompatible with the
        // debugger, so keep them from running while paused.
        exceptions::set_user_irq_bypass(true);
        // The program may have stopped inside a critical section that masks the interrupts we need
        // for serial I/O, so allow all priorities while the debugger is active.
        self.original_priority_mask =
            exceptions::swap_priority_mask(exceptions::PERMISSIVE_PRIORITY_MASK);
        unsafe {
            aarch32_cpu::interrupt::enable();
        }

        let mode = ctx.cpsr.mode();
        assert!(
            mode == Ok(CpuMode::Sys) || mode == Ok(CpuMode::Usr),
            "triggered breakpoint in unsupported CPU mode {mode:?} at {:#x}",
            ctx.program_counter,
        );

        static BKPT_LOG: Once = Once::new();
        BKPT_LOG.call_once(|| {
            if self.interrupt_pending() {
                return; // The user requested the pause, so they already know this.
            }
            logging::warn!("Your program has been paused. Please connect a debugger.");
        });

        self.exception_ctx = ctx.clone();
        self.monitor_status = MonitorStatus::Active;
        self.force_scheduler_suspend = false;
        self.classify_stop();
        self.skip_veneers();
        self.finalize_single_step();
        self.finalize_interrupt();
        self.fixup_manual_bkpt();

        logging::info!(
            "Stopped at {:#010x} ({:?}, thread {})",
            ctx.program_counter,
            self.stop_reason,
            System::current_thread(),
        );

        self.stop_reason
    }

    /// Deactivate the debugger and apply pending changes.
    ///
    /// Returns what the RTOS scheduler (if it exists) should do now that we're about to return to
    /// user code.
    pub fn leave_breakpoint(&mut self, ctx: &mut DebugEventContext) -> SchedulerAction {
        // Write back any modifications back so the debug event handler can apply them.
        *ctx = self.exception_ctx.clone();

        logging::debug!(
            "Resuming at {:#010x} (single_step={}, interrupt={})",
            ctx.program_counter,
            self.single_step_request.is_some(),
            self.interrupt_pending,
        );

        let resuming_to_full = self.single_step_request.is_none() && !self.interrupt_pending;
        // Single steps run with the scheduler off so that we are guaranteed to step the current
        // task, not a different one. - Side note: If PROS implemented ARM's context id register, we
        // could just filter the single step breakpoint by task id and there would be no need for
        // this.
        let should_unpause_scheduler = resuming_to_full && !self.force_scheduler_suspend;

        // Once we leave the debug monitor, we may want to re-enable user IRQ handlers, but now is
        // an awkward time to do that since an IRQ might trigger while we are in the middle of
        // restoring state - so disable IRQs entirely until we resume.
        aarch32_cpu::interrupt::disable();
        exceptions::swap_priority_mask(self.original_priority_mask);
        // If we want to single-step or trigger an async halt we keep user IRQ handlers disabled
        // to ensure we step through main thread code rather than into an ISR.
        exceptions::set_user_irq_bypass(!resuming_to_full);

        self.set_breakpoints_ignored(false);
        self.hw_manager.set_locked(self.original_hw_lock_state);

        if should_unpause_scheduler {
            self.scheduler_suspended_by_debugger = false;
            SchedulerAction::Resume
        } else {
            SchedulerAction::StayPaused
        }
    }

    /// Create a breakpoint that will stop the debugger after a single instruction has been
    /// executed.
    pub fn request_single_step(&mut self) -> Result<(), BreakpointError> {
        if self.single_step_request.is_some() {
            return Ok(());
        }

        logging::debug!(
            "Preparing single step at {:#010x}",
            self.exception_ctx.program_counter
        );

        let kind = if self.exception_ctx.cpsr.thumb() {
            ArmBreakpointKind::Thumb16
        } else {
            ArmBreakpointKind::Arm32
        };

        self.hw_manager.add_breakpoint_at(
            self.exception_ctx.program_counter,
            Specificity::Mismatch,
            kind,
        )?;

        self.single_step_request = Some(SingleStepRequest {
            target_addr: self.exception_ctx.program_counter,
            kind,
        });

        Ok(())
    }

    /// Arm an asynchronous halt in response to an interrupt from GDB.
    ///
    /// Calling this installs a hardware breakpoint which fires on any instructions on which the CPU
    /// is running in user/system/supervisor mode, causing the program to enter into the debug
    /// monitor as soon as any in-progress exceptions have finished. Once stopped, the event is
    /// reported to GDB as SIGINT.
    ///
    /// This may be called from an interrupt context.
    ///
    /// This operation can be considered a stronger variant of [`Self::request_single_step`] which
    /// pauses the program on the *current* instruction rather than the next one. It can be used to
    /// to break out of situations that a single step would not be able to handle, such as a
    /// self-branch (`b .`) in which the program becomes stuck and never advances to the next
    /// instruction.
    pub fn request_interrupt(&mut self) {
        // No need to register another interrupt breakpoint if we already have one ready.
        if self.interrupt_pending {
            return;
        }

        let was_locked = self.hw_manager.locked();
        self.hw_manager.set_locked(false);

        // We always reserve a slot for single steps which we can reuse for this interrupt. If a
        // single step is already active we'll just overwrite that breakpoint slot.
        if let Some(single_step) = self.single_step_request {
            self.hw_manager.remove_breakpoint_at(
                single_step.target_addr,
                Specificity::Mismatch,
                single_step.kind,
            );
        }

        let result = self.hw_manager.add_breakpoint_at(
            ASYNC_HALT_SENTINEL,
            Specificity::Mismatch,
            // The breakpoint kind doesn't really matter here since it just describes how large the
            // dead-zone region we specify is, but the one we specify (ASYNC_HALT_SENTINEL)
            // wouldn't contain either 2-byte or 4-byte instructions.
            ArmBreakpointKind::Arm32,
        );

        self.hw_manager.set_locked(was_locked);

        // This shouldn't fail because we pass a known good address and ensure there's enough
        // available breakpoint slots.
        result.unwrap();
        self.interrupt_pending = true;
        // Ctrl-C events should pause in main thread code instead of the user's framework IRQ
        // handler, so handle IRQs ourselves until we resume user code.
        exceptions::set_user_irq_bypass(true);
    }

    /// Returns whether [`Self::request_interrupt`] has been called but the program has not yet
    /// been stopped.
    #[must_use]
    pub fn interrupt_pending(&self) -> bool {
        self.interrupt_pending
    }

    /// Remove a breakpoint installed by [`Self::request_interrupt`], if any.
    fn finalize_interrupt(&mut self) {
        if self.interrupt_pending {
            self.hw_manager.remove_breakpoint_at(
                ASYNC_HALT_SENTINEL,
                Specificity::Mismatch,
                ArmBreakpointKind::Arm32,
            );
            self.interrupt_pending = false;
        }
    }

    /// Mark the pending single step request (if any) as completed and clean up its state.
    fn finalize_single_step(&mut self) {
        // If we previously wanted to single step, we can permanently remove the breakpoint that
        // supported that now. The single step request is then cleared since we've finished all
        // required cleanup.
        if let Some(single_step) = self.single_step_request.take() {
            self.hw_manager.remove_breakpoint_at(
                single_step.target_addr,
                Specificity::Mismatch,
                single_step.kind,
            );
        }
    }

    /// Moves the program past any long-branch veneers that a single step stopped on.
    ///
    /// The linker inserts these when the destination of a branch is too far away to use a normal
    /// branch instruction, and they're very common in hot/cold-linked PROS programs that need to
    /// call into their cold packages. Veneers aren't given any line info, so GDB doesn't recognize
    /// them as trampolines and incorrectly steps over the entire function instead of stepping into
    /// it. Automatically applying the veneer in v5gdb means that users can step into cold functions
    /// from hot ones in PROS programs, and vice versa.
    ///
    /// Only the veneers generated by GNU ld are handled because vexide programs (which use LLD)
    /// usually don't need veneers as they're not hot-cold linked.
    fn skip_veneers(&mut self) {
        let did_step =
            self.single_step_request.is_some() && self.stop_reason == StopReason::HardwareBreak;
        if !did_step {
            return;
        }

        // Some veneers take multiple passes and could lead to another veneer. The limit prevents
        // getting stuck on veneers that jump to themselves.
        for _ in 0..4 {
            if !apply_veneer_branch(&mut self.exception_ctx) {
                return;
            }
        }
    }

    /// Fetch the reason the last debugger entry occurred.
    fn classify_stop(&mut self) {
        let pc = self.exception_ctx.program_counter;
        self.stop_reason = match self.hw_manager.last_break_reason() {
            // A hardware break while an async halt is armed is the sentinel mismatch firing on the
            // first user instruction, i.e. the response to a Ctrl-C. (The mismatch fires
            // immediately on resume, so when armed it's effectively always the cause.)
            Some(DebugEventReason::Breakpoint) if self.interrupt_pending => StopReason::Interrupt,
            Some(DebugEventReason::Breakpoint) => StopReason::HardwareBreak,
            Some(DebugEventReason::BkptInstr) => match self.query_sw_breakpoint(pc) {
                Some(id) => StopReason::TrackedSoftwareBreak { id },
                None => StopReason::UntrackedSoftwareBreak,
            },
            _ => StopReason::Other,
        }
    }

    /// Acknowledge a manual call to `bkpt` by proceeding to the next instruction.
    fn fixup_manual_bkpt(&mut self) {
        if self.stop_reason == StopReason::UntrackedSoftwareBreak {
            // Normally we try to avoid an infinite loop of breakpoints by replacing tracked
            // software breakpoints with their real instructions and re-running them. But if the
            // `bkpt` *is* the real instruction then we don't need to do the normal
            // replace-and-rerun thing. Instead, we just skip over it because its side-effect has
            // been completed.

            // SAFETY: Since the address was able to be properly fetched, it implies it is valid for
            // reads.
            let instr = unsafe { self.exception_ctx.read_instr() };
            self.exception_ctx.program_counter += instr.size() as u32;
        }
    }

    /// Returns the tracked software breakpoint occupying the given slot, if any.
    pub(crate) fn breakpoint(&self, id: usize) -> Option<SwBreakpoint> {
        self.breaks[id]
    }

    /// Returns whether breakpoints are currently prevented from triggering.
    pub(crate) fn breakpoints_ignored(&self) -> bool {
        self.breaks_paused
    }

    /// Get the working copy of the saved program context.
    pub(crate) fn saved_ctx(&self) -> &DebugEventContext {
        &self.exception_ctx
    }

    pub fn gdb_stop_reason(&self) -> MultiThreadStopReason<u32> {
        if self.monitor_status == MonitorStatus::Exiting {
            return MultiThreadStopReason::Exited(0);
        }

        match self.stop_reason {
            StopReason::HardwareBreak => {
                // We don't use MultiThreadStopReason::DoneStep because it doesn't send thread info
                // to GDB (DoneStep is just an alias for SIGTRAP without thread info). HwBreak is
                // essentially the same message but with thread info set.
                MultiThreadStopReason::HwBreak(System::current_thread())
            }
            // Sometimes GDB will try to skip hardcoded breakpoints it's already seen
            // recently, so we report those as traps instead.
            StopReason::TrackedSoftwareBreak { .. } => {
                MultiThreadStopReason::SwBreak(System::current_thread())
            }
            StopReason::UntrackedSoftwareBreak | StopReason::ResumeFailed | StopReason::Other => {
                MultiThreadStopReason::SignalWithThread {
                    signal: Signal::SIGTRAP,
                    tid: System::current_thread(),
                }
            }
            // A host-requested async halt (GDB Ctrl-C) is reported as SIGINT, which is what GDB is
            // waiting for after sending the interrupt byte.
            StopReason::Interrupt => MultiThreadStopReason::SignalWithThread {
                signal: Signal::SIGINT,
                tid: System::current_thread(),
            },
        }
    }
}

impl Target for V5Target {
    type Arch = ArmV7;
    type Error = FatalError;

    fn base_ops(&mut self) -> BaseOps<'_, Self::Arch, Self::Error> {
        if System::MULTITHREADED {
            BaseOps::MultiThread(self)
        } else {
            BaseOps::SingleThread(self)
        }
    }

    fn support_breakpoints(&mut self) -> Option<BreakpointsOps<'_, Self>> {
        Some(self)
    }

    fn support_monitor_cmd(&mut self) -> Option<MonitorCmdOps<'_, Self>> {
        Some(self)
    }

    fn support_memory_map(&mut self) -> Option<MemoryMapOps<'_, Self>> {
        Some(self)
    }

    fn use_no_ack_mode(&self) -> bool {
        // This helps reconnection work properly. When GDB reconnects, it doesn't know if no-ack is
        // already on. If it is on, GDB will think v5gdb just isn't getting its packets.
        false
    }
}

impl SingleThreadBase for V5Target {
    fn read_registers(&mut self, regs: &mut DebugEventContext) -> TargetResult<(), Self> {
        logging::trace!("Reading all registers");
        *regs = self.exception_ctx.clone();
        Ok(())
    }

    fn write_registers(&mut self, regs: &DebugEventContext) -> TargetResult<(), Self> {
        logging::trace!("Writing all registers");
        self.exception_ctx = regs.clone();
        Ok(())
    }

    fn read_addrs(&mut self, start_addr: u32, data: &mut [u8]) -> TargetResult<usize, Self> {
        logging::trace!("Reading {} bytes at {start_addr:#010x}", data.len());

        let bytes_read = memory::read_memory(start_addr, data);
        if bytes_read == 0 {
            logging::debug!("Memory at {start_addr:#010x} is not readable");
            return Err(TargetError::Errno(HostIoErrno::EFAULT as u8));
        }

        Ok(bytes_read)
    }

    fn write_addrs(&mut self, start_addr: u32, data: &[u8]) -> TargetResult<(), Self> {
        logging::trace!("Writing {} bytes at {start_addr:#010x}", data.len());

        if memory::write_memory(start_addr, data) {
            Ok(())
        } else {
            logging::warn!(
                "Can't write {} bytes at {start_addr:#010x}: memory is not writable",
                data.len(),
            );
            Err(TargetError::Errno(HostIoErrno::EFAULT as u8))
        }
    }

    fn support_resume(&mut self) -> Option<SingleThreadResumeOps<'_, Self>> {
        Some(self)
    }

    fn support_single_register_access(&mut self) -> Option<SingleRegisterAccessOps<'_, (), Self>> {
        Some(self)
    }
}

impl MemoryMap for V5Target {
    fn memory_map_xml(
        &self,
        offset: u64,
        length: usize,
        buf: &mut [u8],
    ) -> TargetResult<usize, Self> {
        let memory_map = include_bytes!("./arch/memory_map.xml");
        if offset > memory_map.len() as u64 {
            return Ok(0);
        }
        let slice = &memory_map[offset as usize..];
        let count = slice.len().min(length);
        buf[..count].copy_from_slice(&slice[..count]);
        Ok(count)
    }
}

/// Applies the branch at the program counter if it appears to be part of one of GNU ld's
/// long-branch veneers.
///
/// Returns whether the program counter was changed. If the veneer's target can't be read, no change
/// is made, but the program would almost certainly fault if resumed.
fn apply_veneer_branch(ctx: &mut DebugEventContext) -> bool {
    /// `bx pc`, which is used at the beginning of some veneers to switch to ARM mode.
    const THUMB_ENTER_ARM: Instruction = Instruction::Thumb16(0x4778);
    /// `ldr pc, [pc, #-4]`, which branches to the address in the next word.
    const ARM_LONG_BRANCH: Instruction = Instruction::Arm(0xe51f_f004);
    /// `ldr r12, [pc]`, which is followed by `bx r12` and then the target address when used in a
    /// veneer.
    const ARM_LOAD_R12: Instruction = Instruction::Arm(0xe59f_c000);
    /// `bx r12`
    const ARM_BX_R12: u32 = 0xe12f_ff1c;

    let pc = ctx.program_counter;
    let target = match ctx.try_read_instr() {
        // This is used at the beginning of veneers used by Thumb tail calls, because the tail call
        // itself can't switch to ARM mode.
        Some(THUMB_ENTER_ARM) => Some(pc + 4),
        // Normal ARM mode veneer.
        Some(ARM_LONG_BRANCH) => memory::read_word(pc + 4),
        // Legacy ARM mode veneer which loads the intermediate value into r12 first.
        Some(ARM_LOAD_R12) if memory::read_word(pc + 4) == Some(ARM_BX_R12) => {
            let target = memory::read_word(pc + 8);
            if let Some(target) = target {
                ctx.registers[12] = target;
            }
            target
        }
        _ => None,
    };
    let Some(target) = target else {
        return false;
    };

    logging::debug!("Automatically applying veneer branch: {pc:#010x} -> {target:#010x}");

    // Like `bx`, loading the PC with `ldr` switches to Thumb if the low bit is set.
    ctx.program_counter = target & !1;
    ctx.cpsr = ctx.cpsr.with_thumb(target & 1 != 0);
    true
}
