(require-builtin helix/core/image-view as helix.)

(provide image-view-supported-path?
         image-view-open-async
         image-view-close!
         image-view-closed?
         image-view-stale?
         image-view-path
         image-view-format
         image-view-width
         image-view-height
         image-view-file-size
         image-view-frame-count
         image-view-truncated?
         image-view-frame-delay
         image-view-render-async
         image-view-sample
         image-render-text
         image-render-metrics
         image-render-apply!
         image-render-clear!
         image-view-focused-viewport
         image-view-set-view-gutters!)

;;@doc
;; Return true when a path's extension names a format the viewer decodes:
;; PNG/APNG, JPEG, GIF, or WebP.
(define image-view-supported-path? helix.image-view-supported-path?)

;;@doc
;; Decode one local image file on a worker thread. The callback receives
;; `("ok" view)` or `("error" message)`. Files are capped at 64 MiB, edges at
;; 16384 pixels, stills at 64 M pixels, and animations at 1000 frames sharing
;; 32 M pixels (later frames are dropped and `image-view-truncated?` is true).
;; JPEG EXIF orientation is applied while decoding.
(define image-view-open-async helix.image-view-open-async)

;;@doc
;; Release a view's frames and delete its Kitty image. Repeated closure
;; returns false.
(define image-view-close! helix.image-view-close!)

;;@doc
;; Return true once a view has been closed.
(define image-view-closed? helix.image-view-closed?)

;;@doc
;; Return true when the view is closed or its file changed on disk.
(define image-view-stale? helix.image-view-stale?)

;;@doc
;; Return the canonical UTF-8 path of a view's file.
(define image-view-path helix.image-view-path)

;;@doc
;; Return the detected format label: PNG, JPEG, GIF, or WebP.
(define image-view-format helix.image-view-format)

;;@doc
;; Return the decoded width in pixels, after EXIF orientation.
(define image-view-width helix.image-view-width)

;;@doc
;; Return the decoded height in pixels, after EXIF orientation.
(define image-view-height helix.image-view-height)

;;@doc
;; Return the file size in bytes captured when the view was opened.
(define image-view-file-size helix.image-view-file-size)

;;@doc
;; Return the number of decoded frames; 1 for still images.
(define image-view-frame-count helix.image-view-frame-count)

;;@doc
;; Return true when an animation exceeded the frame budget and was cut short.
(define image-view-truncated? helix.image-view-truncated?)

;;@doc
;; Return a frame's display duration in milliseconds, at least 20.
(define image-view-frame-delay helix.image-view-frame-delay)

;;@doc
;; Render the viewport of a view on a worker thread.
;;
;; `transform` is `(frame rotation flip-h? flip-v? zoom center-x center-y
;; filter inspect-x inspect-y)`: rotation is 0/90/180/270, zoom is view
;; pixels per image pixel, the center is in oriented image pixels, filter is
;; "auto", "nearest", "linear" or "lanczos", and a negative inspect
;; coordinate disables the reticle. `columns`/`rows` size the viewport in
;; cells, `mode` is "kitty" or "unicode", and `background` is "theme",
;; "checker", "black" or "white". The callback receives `("ok" render)`,
;; `("closed" #false)` or `("error" message)`. Kitty renders upload their
;; pixels as a retained image before the callback runs.
(define image-view-render-async helix.image-view-render-async)

;;@doc
;; Return `(r g b a)` for an oriented pixel of one frame, or #false outside
;; the image: `(image-view-sample view frame rotation flip-h? flip-v? x y)`.
(define image-view-sample helix.image-view-sample)

;;@doc
;; Return the text a render occupies in the viewer buffer.
(define image-render-text helix.image-render-text)

;;@doc
;; Return `(grid-columns grid-rows column0 row0 column1 row1 canvas-width
;; canvas-height zoom)`. The cell rectangle is all zeros when no part of the
;; image is visible.
(define image-render-metrics helix.image-render-metrics)

;;@doc
;; Install a render's colours on the focused view, with the render text
;; starting at char `offset`. Returns false unless the document holds exactly
;; the render text there.
(define image-render-apply! helix.image-render-apply!)

;;@doc
;; Remove the image colours from the focused view.
(define image-render-clear! helix.image-render-clear!)
;;@doc
;; Return the focused view's text area as `(columns rows)`, excluding gutters
;; and the statusline, or #false when there is no focused document.
(define image-view-focused-viewport helix.image-view-focused-viewport)

;;@doc
;; Hide a view's gutters when `hidden?` is true, or restore the configured
;; gutters. Returns false when the view no longer exists.
(define image-view-set-view-gutters! helix.image-view-set-view-gutters!)
