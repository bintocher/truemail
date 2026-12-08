-- Контакты Exchange будут прочитаны заново для получения ChangeKey.
-- Курсор календаря сохраняется для получения удалений за пределами окна.
UPDATE auxiliary_collections SET sync_token=NULL WHERE url='ews-contacts:contacts';

-- В старой базе есть общий ETag человека, для записи нужен ETag его контакта.
DELETE FROM auxiliary_sync_state WHERE kind='google-contacts';
