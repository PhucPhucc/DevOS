CREATE TABLE editor_profiles (
    name TEXT NOT NULL,
    executable TEXT NOT NULL CHECK (substr(executable, 1, 1) = '/'),
    args_template TEXT NOT NULL CHECK (json_valid(args_template) AND json_type(args_template) = 'array'),
    executable_identity TEXT NOT NULL,
    PRIMARY KEY (name, executable)
) STRICT;
