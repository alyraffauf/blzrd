mod deploy;
mod evaluate;

pub use deploy::{build_closure, deploy_closure};
pub use evaluate::{EvalResult, eval_deployments};
