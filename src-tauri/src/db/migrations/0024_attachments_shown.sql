-- Files that came without `Content-Disposition: attachment` were filed as
-- pictures of the text and shown nowhere. Only a picture the text can refer to
-- (it has a content id) may be one; the rest are attachments. Unnamed parts
-- that are machinery of the message itself stay out of sight, as in
-- `mail::parse`. No message body is read here: this must be quick on an
-- imported archive of many gigabytes.
UPDATE attachments SET is_inline = 0
 WHERE is_inline = 1
   AND (COALESCE(content_id, '') = ''
        OR (mime_type IS NOT NULL
            AND lower(mime_type) NOT LIKE 'image/%'
            AND lower(mime_type) <> 'application/octet-stream'))
   AND NOT (COALESCE(filename, '') = ''
            AND (lower(COALESCE(mime_type, '')) LIKE 'text/%'
                 OR lower(COALESCE(mime_type, '')) LIKE 'application/pgp-%'
                 OR lower(COALESCE(mime_type, '')) LIKE 'application/%pkcs7-%'
                 OR (lower(COALESCE(mime_type, '')) LIKE 'message/%'
                     AND lower(mime_type) <> 'message/rfc822')));

UPDATE messages SET has_attachments = 1
 WHERE has_attachments = 0
   AND id IN (SELECT message_id FROM attachments WHERE is_inline = 0);
