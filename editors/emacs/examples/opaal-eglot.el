;;; opaal-eglot.el --- Personal Eglot setup for OPAAL -*- lexical-binding: t; -*-

;;; Commentary:

;; Load this example from your personal configuration before visiting files.
;; Set `opaal-eglot-server' and optionally `opaal-eglot-project-directory'.
;; Start the server explicitly with M-x eglot in an OPAAL buffer.

;;; Code:

(require 'eglot)
(require 'opaal-mode)
(require 'project)

(defvar opaal-eglot-server nil
  "Absolute local path to your installed opaal-language-server.")

(defvar opaal-eglot-project-directory nil
  "Absolute local project directory to select, or nil for standalone files.")

(defvar opaal-eglot-use-discovery (eq system-type 'gnu/linux)
  "Use Linux discovery for the selected project when non-nil.
When nil, send the selected project's explicit manifest URI.")

(defun opaal-eglot--absolute-local-path-p (path)
  "Return non-nil if PATH is an absolute local filename."
  (and (stringp path) (string-prefix-p "/" path) (not (file-remote-p path))))

(defun opaal-eglot--find-project (directory)
  "Return the selected OPAAL project when DIRECTORY is inside it."
  (when (and (derived-mode-p 'opaal-mode)
             (opaal-eglot--absolute-local-path-p opaal-eglot-project-directory)
             (not (file-remote-p directory)))
    (let* ((root (file-name-as-directory
                  (file-truename opaal-eglot-project-directory)))
           (physical-directory (file-name-as-directory (file-truename directory))))
      (when (and (or (equal physical-directory root)
                     (file-in-directory-p physical-directory root))
                 (or (not buffer-file-name)
                     (file-in-directory-p buffer-file-name root)))
        (cons 'opaal-eglot root)))))

(cl-defmethod project-root ((project (head opaal-eglot)))
  (cdr project))

(defun opaal-eglot--contact (_interactive project)
  "Return the configured server contact for PROJECT."
  (when (or (file-remote-p default-directory)
            (file-remote-p (project-root project)))
    (user-error "OPAAL Eglot requires a local buffer and project"))
  (unless (and (opaal-eglot--absolute-local-path-p opaal-eglot-server)
               (file-regular-p opaal-eglot-server)
               (file-executable-p opaal-eglot-server))
    (user-error "Set opaal-eglot-server to an absolute, executable server path"))
  (when (and opaal-eglot-project-directory
             (not (and (opaal-eglot--absolute-local-path-p opaal-eglot-project-directory)
                       (file-directory-p opaal-eglot-project-directory))))
    (user-error "Set opaal-eglot-project-directory to an absolute local directory or nil"))
  (cons opaal-eglot-server
        (when (eq (car-safe project) 'opaal-eglot)
          (if (and (eq system-type 'gnu/linux) opaal-eglot-use-discovery)
              '("--discover-project")
            (let ((manifest (expand-file-name "opaal.toml" (project-root project))))
              (list :initializationOptions
                    (list :opaal (list :projectManifest
                                       (eglot-path-to-uri manifest :truenamep t)))))))))

;; These settings apply to the entire Emacs session using this example.
(setq enable-local-variables nil
      enable-dir-local-variables nil
      enable-local-eval nil)

(add-hook 'project-find-functions #'opaal-eglot--find-project)
(add-to-list 'eglot-server-programs
             '((opaal-mode :language-id "opaal") . opaal-eglot--contact))

(provide 'opaal-eglot)
;;; opaal-eglot.el ends here
