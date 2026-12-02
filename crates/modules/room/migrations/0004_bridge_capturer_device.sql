-- Which install (device) holds the capturer lease: one account signed in on two Macs must not
-- capture the same meeting twice. NULL = unknown (clients older than this column).
ALTER TABLE translation_room.translation_rooms
    ADD COLUMN IF NOT EXISTS bridge_capturer_device text;
