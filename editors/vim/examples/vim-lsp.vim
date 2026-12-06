" Source this example from your personal vimrc after setting g:opaal_lsp_server.
set noexrc nomodeline

let s:root = getcwd(-1)
let s:manifest = s:root .. (s:root ==# '/' ? '' : '/') .. 'opaal.toml'
let s:server = get(g:, 'opaal_lsp_server', '')

function! s:RegisterOpaal() abort
    if type(s:server) != v:t_string || s:server !~# '^/' || !executable(s:server)
        echohl WarningMsg
        echomsg 'OPAAL: set g:opaal_lsp_server to an absolute executable path'
        echohl None
        return
    endif

    let l:argv = [s:server]
    let l:config = {
        \ 'name': 'opaal',
        \ 'allowlist': ['opaal'],
        \ 'cmd': {server -> l:argv},
        \ 'root_uri': {server -> lsp#utils#path_to_uri(s:root)},
        \ }
    if has('linux')
        call add(l:argv, '--discover-project')
    elseif getftype(s:manifest) !=# ''
        let l:config.initialization_options = {
            \ 'opaal': {'projectManifest': lsp#utils#path_to_uri(s:manifest)},
            \ }
    endif
    call lsp#register_server(l:config)
endfunction

augroup opaal_vim_lsp
    autocmd!
    autocmd User lsp_setup call <SID>RegisterOpaal()
augroup END
