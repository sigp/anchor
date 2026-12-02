-- Keep existing registrations intact, including pairs stored more than once.
CREATE INDEX idx_shares_operator_id_share_pubkey ON shares (operator_id, share_pubkey);
