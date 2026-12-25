use crate::cpu::ProgramStatus;

/// All the data captured during an exception about the previous state of the program.
///
/// These fields are placed in a specific order so that `overlay.S` builds the struct properly.
#[derive(Debug, Clone, Default, PartialEq)]
#[repr(C)]
pub struct DebugEventContext {
    /// The Program Status Register from before the exception.
    pub cpsr: ProgramStatus,
    /// The stack pointer from before the exception.
    pub stack_pointer: u32,
    /// The link register from before the exception.
    pub link_register: u32,

    /// Floating point status and control register.
    pub fpscr: u32,
    /// Floating point registers d0 through d31
    pub vfp_registers: [u64; 32],

    /// Registers r0 through r12
    pub registers: [u32; 13],

    /// The address at which the abort occurred.
    ///
    /// This is calculated using the Link Register (`lr`) at abort time, which is set to this
    /// address plus an offset when an exception occurs.
    pub program_counter: u32,
}

// This layout is assumed in overlay.s, so take a good look at that before changing this!
const _: () = {
    use core::mem::offset_of;

    assert!(size_of::<DebugEventContext>() == 0x148);
    assert!(offset_of!(DebugEventContext, cpsr) == 0x0);
    assert!(offset_of!(DebugEventContext, stack_pointer) == 0x4);
    assert!(offset_of!(DebugEventContext, link_register) == 0x8);
    assert!(offset_of!(DebugEventContext, fpscr) == 0xc);
    assert!(offset_of!(DebugEventContext, vfp_registers) == 0x10);
    assert!(offset_of!(DebugEventContext, registers) == 0x110);
    assert!(offset_of!(DebugEventContext, program_counter) == 0x144);
};

impl Registers for DebugEventContext {
    type ProgramCounter = u32;

    fn pc(&self) -> Self::ProgramCounter {
        self.program_counter
    }

    fn gdb_serialize(&self, mut write_byte: impl FnMut(Option<u8>)) {
        let mut send = move |bytes: &[u8]| {
            for &b in bytes {
                write_byte(Some(b));
            }
        };

        for r in self.registers {
            send(&r.to_le_bytes());
        }

        send(&self.stack_pointer.to_le_bytes());
        send(&self.link_register.to_le_bytes());
        send(&self.program_counter.to_le_bytes());
        send(&self.cpsr.raw_value().to_le_bytes());

        for d in self.vfp_registers {
            send(&d.to_le_bytes());
        }

        send(&self.fpscr.to_le_bytes());
    }

    fn gdb_deserialize(&mut self, mut bytes: &[u8]) -> Result<(), ()> {
        fn read<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], ()> {
            let Some((left, right)) = bytes.split_at_checked(N) else {
                return Err(());
            };
            *bytes = right;

            Ok(<[u8; N]>::try_from(left).unwrap())
        }

        for r in &mut self.registers {
            *r = u32::from_le_bytes(read(&mut bytes)?);
        }

        self.stack_pointer = u32::from_le_bytes(read(&mut bytes)?);
        self.link_register = u32::from_le_bytes(read(&mut bytes)?);
        self.program_counter = u32::from_le_bytes(read(&mut bytes)?);
        self.cpsr = ProgramStatus::new_with_raw_value(u32::from_le_bytes(read(&mut bytes)?));

        for d in &mut self.vfp_registers {
            *d = u64::from_le_bytes(read(&mut bytes)?);
        }

        self.fpscr = u32::from_le_bytes(read(&mut bytes)?);

        Ok(())
    }
}

#[cfg(target_arch = "arm")]
pub(crate) mod arm {
    use core::{
        arch::asm,
        array,
        ffi::c_void,
        mem::MaybeUninit,
        sync::atomic::{AtomicBool, AtomicU32, Ordering},
    };

    use aarch32_cpu::asm::{dsb, isb};
    use zynq7000::gic;

    use crate::{
        DEBUGGER, SchedulerAction,
        cpu::{exception::VectorBaseAddressRegister, instruction::Instruction},
        exceptions::DebugEventContext,
    };

    core::arch::global_asm!(
        #[cfg(feature = "freertos")]
        ".set FREERTOS, 1",
        #[cfg(feature = "pros")]
        ".set PROS, 1",
        include_str!("./overlay.s"),
        options(raw),
    );

    /// Size of the Abort mode stack, including the guard region.
    ///
    /// Debug builds use a lot of stack space: e.g. `Command::from_packet` in gdbstub has a ~21 KiB
    /// stack frame, and the same stack is used by the IRQ routines as well.
    const ABORT_STACK_SIZE: usize = 0x10000; // 64KB

    /// Size of the region at the bottom of the Abort mode stack that's filled with
    /// [`STACK_GUARD_PATTERN`] so overflows can be detected.
    const STACK_GUARD_WORDS: usize = 0x1000 / size_of::<u32>(); // 4KB
    const STACK_GUARD_PATTERN: u32 = 0xA5A5_5A5A;

    #[repr(C, align(8))]
    struct AbortStack(MaybeUninit<[u8; const { ABORT_STACK_SIZE }]>);
    static mut ABORT_STACK: AbortStack = AbortStack(MaybeUninit::uninit());

    /// Returns a pointer to the guard region at the bottom of the Abort mode stack.
    const fn stack_guard() -> *mut u32 {
        (&raw mut ABORT_STACK).cast()
    }

    /// Fills the Abort mode stack's guard region with [`STACK_GUARD_PATTERN`].
    ///
    /// # Safety
    ///
    /// The Abort mode stack must not be in use.
    unsafe fn init_stack_guard() {
        for i in 0..STACK_GUARD_WORDS {
            // SAFETY: The stack guard doesn't store any data used by Rust and shouldn't trap when
            // we read it.
            unsafe {
                stack_guard().add(i).write_volatile(STACK_GUARD_PATTERN);
            }
        }
    }

    /// Panics if the Abort mode stack has grown into its guard region.
    ///
    /// The stack is placed right after `.data`, so an overflow can corrupt the user program's
    /// static variables. This stack guard is intended to catch this before we return control to the
    /// user program, since it would be confusing if the user program failed when it was actually
    /// v5gdb's fault.
    fn check_stack_guard() {
        // SAFETY: The stack guard doesn't store any data used by Rust and shouldn't trap when we
        // read it.
        let intact = (0..STACK_GUARD_WORDS)
            .all(|i| unsafe { stack_guard().add(i).read_volatile() } == STACK_GUARD_PATTERN);
        assert!(intact, "v5gdb's Abort mode stack overflowed");
    }

    /// Handles a debug event.
    ///
    /// This function is called from the abort handler routines in `overlay.S` once they've been
    /// activated with [`install_vectors`].
    ///
    /// # Safety
    ///
    /// Must be passed a debug event context that's valid for reads and writes and lives for the
    /// duration of this function call.
    ///
    /// This function must be called with interrupts disabled. The implementation may re-enable them
    /// during the function call, but they will be disabled again before returning.
    ///
    /// The callee must resume the system scheduler if this function returns true.
    #[unsafe(export_name = "v5gdb_handle_debug_event")]
    pub unsafe extern "aapcs" fn handle_debug_event(ctx: *mut DebugEventContext) -> bool {
        let action = unsafe { DEBUGGER.get().unwrap().handle_debug_event(&mut *ctx) };
        // The stack is nearly empty here so there should be enough room to report any overflow.
        check_stack_guard();
        action == SchedulerAction::Resume
    }

    /// Minimum interval, in milliseconds, between calls to `Debugger::poll`.
    const IRQ_POLL_INTERVAL_MS: u32 = 10;

    /// The system time (ms) at which the IRQ hook last ran `Debugger::poll`.
    static LAST_POLL_TIME_MS: AtomicU32 = AtomicU32::new(0);

    /// Whether `v5gdb_irq_handler` should service IRQs itself instead of chaining to the user's
    /// IRQ handler.
    ///
    /// Framework IRQ handlers may switch into a CPU mode where hardware breakpoints fire (PROS does
    /// this) or cause race conditions with data accessed by the debugger. This must be set whenever
    /// that would be a problem, including whenever the debug monitor is active and while a single
    /// step / async halt is armed (otherwise it could fire inside the PROS IRQ handler instead of
    /// in the interrupted code).
    static BYPASS_USER_IRQ: AtomicBool = AtomicBool::new(false);

    /// Sets whether v5gdb services IRQs manually instead of relying on the user/framework's ISRs.
    ///
    /// This can be enabled to avoid accidentally running user code when the program should be
    /// paused, but should be turned back off during normal execution so context switches and any
    /// custom IRQ handlers work as expected.
    pub(crate) fn set_user_irq_bypass(bypass: bool) {
        BYPASS_USER_IRQ.store(bypass, Ordering::Relaxed);
    }

    /// GIC priority mask value that lets interrupts of every priority through.
    pub(crate) const PERMISSIVE_PRIORITY_MASK: u8 = u8::MAX;

    /// Sets the GIC's interrupt priority mask (ICCPMR) and returns the previous value.
    ///
    /// Only interrupts with a priority value lower than the mask are signaled to the CPU.
    pub(crate) fn swap_priority_mask(mask: u8) -> u8 {
        // SAFETY: Only the debugger and the RTOS modify ICCPMR, and the user's RTOS can't run while
        // the debug monitor is active.
        let mut gicc = unsafe { gic::CpuInterfaceRegisters::new_mmio_fixed() };

        let old = gicc.read_pmr().priority();
        gicc.write_pmr(gic::PriorityRegister::ZERO.with_priority(mask));
        // Make sure the new mask takes effect before continuing (FreeRTOS does this too).
        dsb();
        isb();

        old
    }

    /// IRQ handler callback.
    ///
    /// This is called from `v5gdb_irq_handler` at the beginning of every IRQ exception and is
    /// responsible for periodically invoking [`Debugger::poll`](crate::Debugger::poll).
    ///
    /// Returns whether the IRQ should bypass the user's IRQ handler and be serviced by
    /// [`irq_dispatch`] instead.
    ///
    /// # Notes
    ///
    /// This runs in interrupt context on VEXos's 8 KiB IRQ-mode stack, so it must remain fairly
    /// lightweight with no allocation or blocking or calls to non-thread-safe functions.
    #[unsafe(export_name = "v5gdb_irq_poll")]
    pub extern "aapcs" fn irq_poll() -> bool {
        let now = unsafe { vex_sdk::vexSystemTimeGet() };
        let last = LAST_POLL_TIME_MS.load(Ordering::Relaxed);

        // `wrapping_sub` keeps this correct across a u32 millisecond wraparound.
        if now.wrapping_sub(last) >= IRQ_POLL_INTERVAL_MS {
            LAST_POLL_TIME_MS.store(now, Ordering::Relaxed);

            if let Some(debugger) = DEBUGGER.get() {
                debugger.poll();
            }
        }

        // This is read after polling since that may have updated it (e.g. for an async halt).
        BYPASS_USER_IRQ.load(Ordering::Relaxed)
    }

    /// Services an IRQ by directly calling into VEXos's interrupt handlers.
    ///
    /// # Safety
    ///
    /// - Must only be called from `v5gdb_irq_handler` in Abort mode with IRQs disabled.
    /// - This function will re-enable interrupts internally, but they will be disabled again before
    ///   returning.
    #[unsafe(export_name = "v5gdb_irq_dispatch")]
    unsafe extern "aapcs" fn irq_dispatch() {
        // See also FreeRTOS_IRQ_Handler from PROS.

        // SAFETY: We only service interrupts from the IRQ handler, so there is no risk of a
        // data race.
        let mut gicc = unsafe { gic::CpuInterfaceRegisters::new_mmio_fixed() };

        let iar = gicc.read_iar();
        // This will re-enable interrupts.
        unsafe {
            vex_sdk::vexSystemApplicationIRQHandler(iar.raw_value());
        }

        // Disable IRQs again so that writing to EOIR doesn't allow the same priority of interrupt
        // to be immediately taken before we clean up the stack.
        aarch32_cpu::interrupt::disable();
        dsb(); // Ensure IRQs are masked before starting on the EOIR write.
        isb();

        gicc.write_eoir(iar);
    }

    static ORIGINAL_VECTOR_ADDRESSES_SET: AtomicBool = AtomicBool::new(false);

    /// Registers a set of custom CPU exception handlers that can handle debug events.
    pub fn install_vectors() {
        unsafe extern "C" {
            #[link_name = "v5gdb_debugger_vector_table"]
            static debugger_vector_table: c_void;
            #[link_name = "v5gdb_original_vector_addresses"]
            static mut original_vector_addresses: [u32; 8];
        }

        if !ORIGINAL_VECTOR_ADDRESSES_SET.swap(true, Ordering::Relaxed) {
            let old_vbar = VectorBaseAddressRegister::read();

            critical_section::with(|_| unsafe {
                // No exceptions should be allowed to occur while updating the vector table,
                // since the vector table is responsible for handling those
                // exceptions.
                asm!("cpsid f", options(nostack, nomem, preserves_flags));

                init_stack_guard();

                // The default stack that VEXos gives us in abort mode is only 1kb, which is
                // extremely inadequate for what we're doing in the debug event handler, so we
                // need to load our own stack region.
                //
                // In an effort to avoid requiring linkerscript modification, we're storing this
                // stack as an uninitialized static global rather than giving it it's own
                // explicit linker section.
                asm!(
                    // abort mode
                    "cps #0b10111",
                    "ldr sp, ={abort_stack}+{stack_size}",
                    // back to sys mode
                    "cps #0b11111",
                    abort_stack = sym ABORT_STACK,
                    stack_size = const ABORT_STACK_SIZE,
                    options(nostack, preserves_flags)
                );

                original_vector_addresses =
                    array::from_fn(|i| old_vbar.ptr().byte_add(i * size_of::<u32>()) as u32);

                dsb();

                asm!("cpsie f", options(nostack, nomem, preserves_flags));
            });
        }

        unsafe {
            let overlay_table_ptr = &raw const debugger_vector_table;
            VectorBaseAddressRegister::new(overlay_table_ptr.cast()).write();
        }
    }

    impl DebugEventContext {
        /// Read the ARM/Thumb instruction which the exception would return to.
        ///
        /// # Safety
        ///
        /// The caller must ensure the return address is valid for volatile reads. This might not be
        /// the case if, for example, the exception was a prefetch abort caused by the instruction
        /// being inaccessible.
        #[must_use]
        pub unsafe fn read_instr(&self) -> Instruction {
            let ptr = self.program_counter as *mut u32;
            unsafe { Instruction::read(ptr, self.cpsr.thumb()) }
        }

        /// Read the ARM/Thumb instruction which the exception would return to, or return None if
        /// the program counter is misaligned or unreadable.
        #[must_use]
        pub fn try_read_instr(&self) -> Option<Instruction> {
            Instruction::try_read(self.program_counter, self.cpsr.thumb())
        }

        /// Load the address or instruction which the faulting instruction attempted to operate on.
        ///
        /// # Safety
        ///
        /// This function accesses CPU state that's set post-exception. The caller must ensure that
        /// this state has not been invalidated.
        #[must_use]
        pub unsafe fn target(&self) -> usize {
            let target: usize;

            unsafe {
                core::arch::asm!(
                    "mrc p15, 0, {ifar}, c6, c0, 1",
                    ifar = out(reg) target,
                    options(nomem, nostack, preserves_flags)
                );
            }

            target
        }
    }
}

#[cfg(target_arch = "arm")]
pub use arm::*;
use gdbstub::arch::Registers;
