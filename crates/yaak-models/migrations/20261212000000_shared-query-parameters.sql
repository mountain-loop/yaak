ALTER TABLE workspaces ADD COLUMN url_parameters TEXT NOT NULL DEFAULT '[]';
ALTER TABLE folders ADD COLUMN url_parameters TEXT NOT NULL DEFAULT '[]';
