CREATE TABLE IF NOT EXISTS accounts (
    id INTEGER PRIMARY KEY,
    login_key TEXT NOT NULL UNIQUE
);

CREATE TABLE IF NOT EXISTS characters (
    id INTEGER PRIMARY KEY,
    account_id INTEGER NOT NULL REFERENCES accounts (id),
    name TEXT NOT NULL,
    level INTEGER NOT NULL,
    experience INTEGER NOT NULL,
    money INTEGER NOT NULL,
    premium INTEGER NOT NULL,
    vip INTEGER NOT NULL DEFAULT 0,
    life REAL,
    stamina REAL NOT NULL DEFAULT 0,
    radiation REAL NOT NULL DEFAULT 0,
    food REAL NOT NULL DEFAULT 0,
    water REAL NOT NULL DEFAULT 0,
    work_points REAL NOT NULL DEFAULT 0,
    studying INTEGER NOT NULL DEFAULT 0,
    healed_at INTEGER NOT NULL DEFAULT 0,
    vip_until INTEGER NOT NULL DEFAULT 0,
    base INTEGER NOT NULL DEFAULT 0,
    location INTEGER NOT NULL DEFAULT 0,
    appearance BLOB NOT NULL DEFAULT x''
);

CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY,
    character_id INTEGER NOT NULL REFERENCES characters (id),
    bag INTEGER NOT NULL,
    cell INTEGER NOT NULL,
    count INTEGER NOT NULL,
    durability REAL NOT NULL,
    template INTEGER NOT NULL,
    param INTEGER NOT NULL DEFAULT 0,
    parts TEXT NOT NULL DEFAULT '',
    improve_level INTEGER NOT NULL DEFAULT 0,
    improve_fails INTEGER NOT NULL DEFAULT 0,
    durability_lost INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS fish (
    id INTEGER PRIMARY KEY,
    character_id INTEGER NOT NULL REFERENCES characters (id),
    species INTEGER NOT NULL,
    grams INTEGER NOT NULL,
    size_class INTEGER NOT NULL,
    list INTEGER NOT NULL,
    experience INTEGER NOT NULL,
    bait INTEGER NOT NULL,
    traits TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS records (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    species INTEGER NOT NULL,
    grams INTEGER NOT NULL,
    location INTEGER NOT NULL DEFAULT 0,
    bait INTEGER NOT NULL DEFAULT 1010,
    PRIMARY KEY (character_id, species)
);

CREATE TABLE IF NOT EXISTS catches (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    species INTEGER NOT NULL,
    count INTEGER NOT NULL,
    grams INTEGER NOT NULL,
    PRIMARY KEY (character_id, species)
);

CREATE TABLE IF NOT EXISTS bag_extra (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    bag INTEGER NOT NULL,
    cells INTEGER NOT NULL,
    PRIMARY KEY (character_id, bag)
);

CREATE TABLE IF NOT EXISTS known_recipes (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    recipe INTEGER NOT NULL,
    uses INTEGER NOT NULL,
    PRIMARY KEY (character_id, recipe)
);

CREATE TABLE IF NOT EXISTS skills (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    perk INTEGER NOT NULL,
    level INTEGER NOT NULL,
    experience REAL NOT NULL,
    PRIMARY KEY (character_id, perk)
);

CREATE TABLE IF NOT EXISTS board_tasks (
    id INTEGER PRIMARY KEY,
    character_id INTEGER NOT NULL REFERENCES characters (id),
    base INTEGER NOT NULL,
    category INTEGER NOT NULL,
    task INTEGER NOT NULL,
    quality INTEGER NOT NULL,
    title INTEGER NOT NULL,
    species INTEGER NOT NULL,
    bait INTEGER NOT NULL,
    target INTEGER NOT NULL,
    min_grams INTEGER NOT NULL,
    max_grams INTEGER NOT NULL,
    progress INTEGER NOT NULL,
    reward TEXT NOT NULL,
    ends_at INTEGER NOT NULL,
    kind INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS quest_values (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    name TEXT NOT NULL,
    value INTEGER NOT NULL,
    PRIMARY KEY (character_id, name)
);

CREATE TABLE IF NOT EXISTS reputation (
    character_id INTEGER NOT NULL REFERENCES characters (id),
    faction INTEGER NOT NULL,
    points INTEGER NOT NULL,
    PRIMARY KEY (character_id, faction)
);

CREATE TABLE IF NOT EXISTS gather_points (
    base INTEGER NOT NULL,
    point INTEGER NOT NULL,
    kind INTEGER NOT NULL,
    resource INTEGER NOT NULL,
    respawn_at INTEGER NOT NULL,
    PRIMARY KEY (base, point)
);

CREATE TABLE IF NOT EXISTS letters (
    id INTEGER PRIMARY KEY,
    to_character INTEGER NOT NULL,
    from_character INTEGER NOT NULL,
    from_name TEXT NOT NULL,
    subject TEXT NOT NULL,
    body TEXT NOT NULL,
    money INTEGER NOT NULL,
    sent_at INTEGER NOT NULL,
    seen INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS letter_items (
    id INTEGER PRIMARY KEY,
    letter_id INTEGER NOT NULL REFERENCES letters (id),
    count INTEGER NOT NULL,
    durability REAL NOT NULL,
    template INTEGER NOT NULL,
    param INTEGER NOT NULL DEFAULT 0,
    parts TEXT NOT NULL DEFAULT ''
);

CREATE TABLE IF NOT EXISTS id_sequence (
    only_row INTEGER PRIMARY KEY CHECK (only_row = 1),
    next_id INTEGER NOT NULL
);

INSERT OR IGNORE INTO id_sequence (only_row, next_id) VALUES (1, 1);

CREATE INDEX IF NOT EXISTS characters_by_account ON characters (account_id);
CREATE INDEX IF NOT EXISTS items_by_character ON items (character_id);
CREATE INDEX IF NOT EXISTS letters_by_character ON letters (to_character);
CREATE INDEX IF NOT EXISTS letter_items_by_letter ON letter_items (letter_id);
CREATE INDEX IF NOT EXISTS fish_by_character ON fish (character_id);
