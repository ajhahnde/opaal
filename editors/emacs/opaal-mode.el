;;; opaal-mode.el --- Major mode for OPAAL source -*- lexical-binding: t; -*-

;;; Commentary:

;; Recognize .opaal files and provide syntax highlighting and comment commands.

;;; Code:

(defvar opaal-mode-syntax-table
  (let ((table (make-syntax-table)))
    (modify-syntax-entry ?_ "w" table)
    (modify-syntax-entry ?' "\"" table)
    (modify-syntax-entry ?\" "|" table)
    (modify-syntax-entry ?\\ "\\" table)
    (modify-syntax-entry ?# "." table)
    (modify-syntax-entry ?\n ">" table)
    (modify-syntax-entry ?\( "()" table)
    (modify-syntax-entry ?\) ")(" table)
    (modify-syntax-entry ?\[ "(]" table)
    (modify-syntax-entry ?\] ")[" table)
    (modify-syntax-entry ?{ "(}" table)
    (modify-syntax-entry ?} "){" table)
    table)
  "Syntax table for `opaal-mode'.")

(defconst opaal-mode--font-lock-keywords
  `((,(regexp-opt '("action" "break" "catch" "continue" "def" "else" "enum"
                    "export" "for" "if" "import" "in" "let" "match" "mut"
                    "return" "task" "throw" "try" "type" "unset" "while")
                  'words)
     . font-lock-keyword-face)
    (,(regexp-opt '("false" "null" "true") 'words) . font-lock-constant-face)))

(defconst opaal-mode--syntax-tokens
  ;; Consume compound operators so an arrow's final > is distinguishable
  ;; from the > that can introduce a comment.
  (rx (or (group "\\") (group "#") (group (or "->" "=>"))
          (group (any "{}")) "..." "..=" ".." ">>"
          (seq (any "=!<>+*/%-") "="))))

(defun opaal-mode--brace-depths (position end depths)
  "Process the brace at POSITION and return updated interpolation DEPTHS.
Use END as the limit when skipping an escaped brace pair."
  (let* ((state (save-excursion (syntax-ppss position)))
         (string (nth 3 state))
         (brace (char-after position)))
    (cond
     ((eq string t)
      (cond
       ((and (< (point) end) (eq (char-after) brace))
        (forward-char)
        depths)
       ((eq brace ?{)
        (put-text-property position (1+ position) 'syntax-table (string-to-syntax "|"))
        (cons 0 depths))
       (t depths)))
     ((and depths (not string) (not (nth 4 state)))
      (cond
       ((eq brace ?{) (cons (1+ (car depths)) (cdr depths)))
       ((zerop (car depths))
        (put-text-property position (1+ position) 'syntax-table (string-to-syntax "|"))
        (cdr depths))
       (t (cons (1- (car depths)) (cdr depths)))))
     (t depths))))

(defun opaal-mode--syntax-propertize (start end)
  "Apply context-dependent OPAAL syntax between START and END."
  (goto-char start)
  ;; Preserve the brace depth of each open interpolation between passes.
  ;; A fence closes the current string at { and resumes it at the matching }.
  (let ((depths (when (> start (point-min))
                  (get-text-property (1- start) 'opaal-mode--interpolation-depths)))
        (segment-start start))
    (remove-text-properties start end '(opaal-mode--interpolation-depths nil))
    (while (re-search-forward opaal-mode--syntax-tokens end t)
      (let ((position (match-beginning 0))
            (backslash (match-beginning 1))
            (hash (match-beginning 2))
            (arrow (match-beginning 3))
            (brace (match-beginning 4))
            (previous-depths depths))
        (cond
         (backslash
          (let* ((state (save-excursion (syntax-ppss position)))
                 (string (nth 3 state)))
            (cond
             ((or (eq string ?') (nth 4 state))
              (put-text-property position (1+ position) 'syntax-table
                                 (string-to-syntax ".")))
             ((and (eq string t) (looking-at (rx "u{" (* hex-digit) (? "}")))
                   (<= (match-end 0) end))
              (goto-char (match-end 0)))
             ((< (point) end) (forward-char)))))
         (hash
          (when (or (= position (point-min))
                    (and (memq (char-before position)
                               '(?\s ?\t ?\n ?\; ?| ?& ?< ?> ?\( ?\) ?{ ?} ?\[ ?\]))
                         (not (nth 5 (save-excursion (syntax-ppss (1- position)))))))
            (put-text-property position (1+ position) 'syntax-table
                               (string-to-syntax "<"))))
         ((and arrow (< (point) end) (eq (char-after) ?#))
          (forward-char))
         (brace
          (setq depths (opaal-mode--brace-depths position end depths))))
        (unless (eq previous-depths depths)
          (when previous-depths
            (put-text-property segment-start position
                               'opaal-mode--interpolation-depths previous-depths))
          (setq segment-start position))))
    (when depths
      (put-text-property segment-start end 'opaal-mode--interpolation-depths depths))))

;;;###autoload
(define-derived-mode opaal-mode prog-mode "OPAAL"
  "Edit OPAAL source files."
  :syntax-table opaal-mode-syntax-table
  (setq-local font-lock-defaults '(opaal-mode--font-lock-keywords)
              syntax-propertize-function #'opaal-mode--syntax-propertize
              comment-start "# "
              comment-end ""
              comment-start-skip "#+[ \t]*"
              comment-use-syntax t)
  (add-hook 'syntax-propertize-extend-region-functions
            #'syntax-propertize-wholelines nil t))

;;;###autoload
(add-to-list 'auto-mode-alist '("\\.opaal\\'" . opaal-mode))

(provide 'opaal-mode)
;;; opaal-mode.el ends here
