CREATE TABLE fee_recipient_history (
    block_number INTEGER NOT NULL,
    log_index INTEGER NOT NULL,
    block_timestamp INTEGER NOT NULL,
    owner BLOB NOT NULL CHECK (length(owner) = 20),
    recipient BLOB NOT NULL CHECK (length(recipient) = 20),
    PRIMARY KEY (block_number, log_index)
);

CREATE INDEX idx_fee_recipient_history_owner_cutoff
    ON fee_recipient_history (owner, block_number DESC, log_index DESC);

CREATE TABLE fee_recipient_checkpoint (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    block_number INTEGER NOT NULL,
    block_hash BLOB NOT NULL CHECK (length(block_hash) = 32),
    block_timestamp INTEGER NOT NULL
);
