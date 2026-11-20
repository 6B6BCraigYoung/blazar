-- Notebook runtime paths used by the Hub, including persistent token files outside
-- its data directory. Helpers run with a separate environment and read only paths.
CREATE TABLE hub_private_paths (
    kind TEXT NOT NULL CHECK (kind IN ('protected', 'working_directory')),
    path BLOB NOT NULL CHECK (length(path) > 0),
    PRIMARY KEY(kind,path)
) STRICT;
