CREATE TABLE IF NOT EXISTS exchange_calendar_cursor_before_0075 (
    calendar_id INTEGER PRIMARY KEY,
    sync_token TEXT NOT NULL
);

UPDATE calendars AS calendar
   SET sync_token = (SELECT saved.sync_token FROM exchange_calendar_cursor_before_0075 saved
                      WHERE saved.calendar_id=calendar.id)
 WHERE calendar.url='ews-calendar:calendar' AND calendar.sync_token IS NULL
   AND calendar.id IN (SELECT calendar_id FROM exchange_calendar_cursor_before_0075);

DROP TABLE exchange_calendar_cursor_before_0075;
