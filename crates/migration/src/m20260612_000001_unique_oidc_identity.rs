use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name("snap_users_tripartite_platform_identity_idx")
                    .table(SnapUsersTripartite::Table)
                    .col(SnapUsersTripartite::Platform)
                    .col(SnapUsersTripartite::UniqueId)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_index(
                Index::drop()
                    .name("snap_users_tripartite_platform_identity_idx")
                    .table(SnapUsersTripartite::Table)
                    .to_owned(),
            )
            .await
    }
}

#[derive(DeriveIden)]
enum SnapUsersTripartite {
    Table,
    Platform,
    UniqueId,
}
