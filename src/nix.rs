mod deploy;
mod evaluate;

pub use deploy::{
    build_closures, copy_closure, deploy_closure, prewarm_target, BuildLifecycle, DeployEvent,
    DeployOptions, PrewarmedTarget,
};
pub use evaluate::{eval_deployments, EvalResult};
