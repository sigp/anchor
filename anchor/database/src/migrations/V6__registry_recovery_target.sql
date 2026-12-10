-- Preserve the highest committed block that a schedule reset must rebuild before duties resume.
ALTER TABLE metadata ADD COLUMN registry_recovery_target INTEGER CHECK (registry_recovery_target >= 0);
