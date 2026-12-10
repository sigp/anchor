-- A NULL covered block identifies history processed by a reader without a schedule record.
ALTER TABLE metadata ADD COLUMN registration_fork_epoch INTEGER CHECK (registration_fork_epoch >= 0);
ALTER TABLE metadata ADD COLUMN registration_covered_block INTEGER CHECK (registration_covered_block >= 0);
