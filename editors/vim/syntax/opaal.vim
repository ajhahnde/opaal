if exists('b:current_syntax')
    finish
endif

syntax case match
syntax keyword opaalDeclaration action def enum let mut task type unset
syntax keyword opaalImport export import
syntax keyword opaalConditional else if match
syntax keyword opaalRepeat for in while
syntax keyword opaalStatement break catch continue return throw try
syntax keyword opaalBoolean false true
syntax keyword opaalNull null

syntax match opaalNumber /\<[0-9][0-9_]*\%(\.[0-9][0-9_]*\)\=\%([eE][+-]\=[0-9][0-9_]*\)\=\>/
syntax match opaalNumber /\<0[xX][0-9A-Fa-f_]\+\>/
syntax match opaalNumber /\<0[oO][0-7_]\+\>/
syntax match opaalNumber /\<0[bB][01_]\+\>/
syntax match opaalOperator /\.\.\%([.=]\)\=\|::\|->\|=>\|&&\||[|&]\|>>\|>&\|[=<>+*\/%!-]=\|[;=<>+*\/%!^&|-]/
syntax match opaalComment /\%(^\|[ \t;|&<>(){}\[\]]\)\@<=#.*$/
syntax match opaalDocumentation /^\s*\zs##.*$/
syntax match opaalBareEscape /\\./

syntax cluster opaalExpression contains=opaalDeclaration,opaalImport,opaalConditional,opaalRepeat,opaalStatement,opaalBoolean,opaalNull,opaalNumber,opaalOperator,opaalComment,opaalDocumentation,opaalBareEscape,opaalSingleString,opaalDoubleString
syntax region opaalSingleString start=/'/ end=/'/
syntax region opaalDoubleString start=/"/ skip=/\\./ end=/"/ contains=opaalInterpolation,opaalStringEscape
syntax region opaalInterpolation matchgroup=opaalInterpolationDelimiter start=/{/ end=/}/ contained contains=@opaalExpression,opaalNestedBrace
syntax region opaalNestedBrace start=/{/ end=/}/ transparent contained contains=@opaalExpression,opaalNestedBrace
syntax match opaalStringEscape /\\\%([\\\"nrt0]\|u{[0-9A-Fa-f]\+}\|$\)\|{{\|}}/ contained
syntax sync minlines=50

highlight default link opaalDeclaration Keyword
highlight default link opaalImport Include
highlight default link opaalConditional Conditional
highlight default link opaalRepeat Repeat
highlight default link opaalStatement Statement
highlight default link opaalBoolean Boolean
highlight default link opaalNull Constant
highlight default link opaalNumber Number
highlight default link opaalOperator Operator
highlight default link opaalComment Comment
highlight default link opaalDocumentation SpecialComment
highlight default link opaalBareEscape SpecialChar
highlight default link opaalSingleString String
highlight default link opaalDoubleString String
highlight default link opaalInterpolationDelimiter Special
highlight default link opaalStringEscape SpecialChar

let b:current_syntax = 'opaal'
