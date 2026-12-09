- **macOS file drags hand the target a real `NSURL`, so sandboxed apps can read the file.** A
  pure file drag now passes each file's `NSURL` itself as the `NSPasteboardWriting` object
  (one dragging item per file) instead of a hand-built pasteboard item carrying the file URL
  as strings plus the bare path as plain text. Only a real `NSURL` writer makes AppKit write
  the canonical file-reference URL, bridge the file's content type into a Mac Catalyst drop
  session, and issue the sandbox read extension a sandboxed target such as WhatsApp needs —
  drops onto WhatsApp, Messages, Notes and Telegram now arrive as files instead of failing or
  landing as a path string. Text, PNG and custom-MIME payloads are unchanged: on a mixed drag
  they ride on one trailing pasteboard item beside the file writers, and custom data that
  replaces `public.file-url`/`public.url` keeps the old string-item form. The drag operations
  offered are unchanged (copy unless the item allows move/link; `Generic` is never offered).
