pub mod antigravity_acp;
pub mod chat_completions;
pub mod prompt_converters;
pub mod provider_aux;
pub mod resumable;
pub mod speech_translate_search;
pub mod stable_diffusion;
pub mod text_kobold;

pub use chat_completions::router as chat_completions_router;
pub use provider_aux::{
    anthropic_router, google_router, horde_router, nanogpt_router, novelai_router, openai_router,
    openrouter_router,
};
pub use resumable::resumable_router;
pub use speech_translate_search::{
    azure_router, minimax_router, search_router, speech_router, translate_router,
    volcengine_router,
};
pub use stable_diffusion::router as stable_diffusion_router;
pub use text_kobold::{kobold_router, text_completions_router};
