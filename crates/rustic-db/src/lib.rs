pub mod connection;
pub mod error;
pub mod models;
pub mod read_pool;

mod archive_repo;
mod chat_search_repo;
mod external_agent_repo;
mod file_history_repo;
mod github_repo;
mod project_repo;
mod settings_repo;
mod task_repo;
mod todo_repo;

pub use chat_search_repo::{ChatMeta, ChatTermStats, ChatTextBlock};
pub use connection::Database;
pub use error::{DbError, Result};
pub use models::*;
pub use read_pool::{PooledDb, ReadPool};
