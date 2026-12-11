pub use sea_orm_migration::prelude::*;

// Keep the deployed migration byte-for-byte stable while containing its historical lints.
#[allow(dead_code, unused_must_use)]
mod m20240904_020441_create_table;
mod m20260612_000001_unique_oidc_identity;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20240904_020441_create_table::Migration),
            Box::new(m20260612_000001_unique_oidc_identity::Migration),
        ]
    }
}
