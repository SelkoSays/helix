(require-builtin helix/core/terminal-graphics as helix.)

(provide kitty-graphics-available?
         terminal-cell-pixel-size
         terminal-cell-pixel-size-reported?)

;;@doc
;; Return true when the terminal answered the Kitty graphics capability probe.
;; Multiplexers (tmux, screen) and unknown backends report false.
(define kitty-graphics-available? helix.kitty-graphics-available?)

;;@doc
;; Return the terminal cell size in pixels as `(width height)`. Terminals that
;; do not report pixel geometry yield the 8x16 fallback.
(define terminal-cell-pixel-size helix.terminal-cell-pixel-size)

;;@doc
;; Return true when the cell size came from the terminal rather than the
;; 8x16 fallback.
(define terminal-cell-pixel-size-reported? helix.terminal-cell-pixel-size-reported?)
