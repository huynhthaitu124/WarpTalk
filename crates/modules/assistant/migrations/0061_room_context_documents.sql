-- Per-meeting document choice: which workspace documents WarpBot may search in this room.
-- NULL = all documents (default); an empty array = none. The folder label becomes optional so a
-- room can have documents chosen without a folder.
ALTER TABLE assistant.room_context ALTER COLUMN label DROP NOT NULL;
ALTER TABLE assistant.room_context ADD COLUMN IF NOT EXISTS document_ids uuid[];
