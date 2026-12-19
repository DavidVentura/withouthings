-- Which of the phone's notifications reach the watch. A preference of the
-- wearer's rather than of any one watch, so it belongs to no device.
-- A NULL day set is a rule that holds at every hour of every day; NULL minutes
-- with a day set hold all day on those days.
CREATE TABLE notification_rule (
    id           INTEGER PRIMARY KEY,
    app          TEXT NOT NULL CHECK (length(app) > 0),
    days         INTEGER CHECK (days BETWEEN 1 AND 127),
    start_minute INTEGER CHECK (start_minute BETWEEN 0 AND 1439),
    end_minute   INTEGER CHECK (end_minute BETWEEN 0 AND 1439),
    CHECK ((start_minute IS NULL) = (end_minute IS NULL)),
    CHECK (days IS NOT NULL OR start_minute IS NULL),
    CHECK (start_minute IS NULL OR start_minute != end_minute)
) STRICT;

-- No rows for a rule means it admits anyone.
CREATE TABLE notification_rule_sender (
    rule_id INTEGER NOT NULL REFERENCES notification_rule (id) ON DELETE CASCADE,
    name    TEXT NOT NULL CHECK (length(name) > 0),
    PRIMARY KEY (rule_id, name)
) STRICT;
