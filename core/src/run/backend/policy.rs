use crate::SystemTime;

pub trait ExecutionPolicy {
    fn select(&mut self, context: PolicyContext) -> ExecutionMode;
}

#[derive(Clone, Copy, Debug)]
pub struct PolicyContext {
    /// Remaining budget for an execution step.
    pub budget: SystemTime,
    /// Previous invocations of the block; zero on a cache miss.
    pub hits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecutionMode {
    Interpreter,
    CachedInterpreter,
    /// Compile on first use and fall back to the decoded block when needed.
    #[cfg(feature = "jit")]
    Jit,
    /// Use the same native code but return to the dispatcher after each block.
    #[cfg(feature = "jit")]
    JitUnlinked,
}

/// Keep cold code in the interpreter and compile frequently invoked blocks.
#[cfg(feature = "jit")]
pub struct JitPolicy {
    pub threshold: u64,
}

#[cfg(feature = "jit")]
impl ExecutionPolicy for JitPolicy {
    fn select(&mut self, context: PolicyContext) -> ExecutionMode {
        match DefaultPolicy.select(context) {
            ExecutionMode::CachedInterpreter if context.hits >= self.threshold => {
                ExecutionMode::Jit
            }
            mode => mode,
        }
    }
}

impl ExecutionPolicy for ExecutionMode {
    fn select(&mut self, _: PolicyContext) -> ExecutionMode {
        *self
    }
}

#[derive(Default)]
pub struct DefaultPolicy;

impl ExecutionPolicy for DefaultPolicy {
    fn select(&mut self, context: PolicyContext) -> ExecutionMode {
        if context.budget < 8 {
            ExecutionMode::Interpreter
        } else {
            ExecutionMode::CachedInterpreter
        }
    }
}
