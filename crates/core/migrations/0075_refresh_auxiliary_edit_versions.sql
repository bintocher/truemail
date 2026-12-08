-- События и контакты Exchange получат ChangeKey при следующей проверке.
UPDATE calendars SET sync_token=NULL WHERE url='ews-calendar:calendar';
UPDATE auxiliary_collections SET sync_token=NULL WHERE url='ews-contacts:contacts';

-- В старой базе есть общий ETag человека, для записи нужен ETag его контакта.
DELETE FROM auxiliary_sync_state WHERE kind='google-contacts';
