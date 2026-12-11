-- A bulk Archive or Restore moves articles between Read later and the Archive: undo needs both
-- memberships as they were.
CREATE TABLE IF NOT EXISTS bulk_prev_saved (
    scope INTEGER NOT NULL REFERENCES bulk_scopes(id) ON DELETE CASCADE,
    article INTEGER NOT NULL,
    prev_starred INTEGER NOT NULL,
    prev_archived INTEGER NOT NULL,
    PRIMARY KEY (scope, article)
);
