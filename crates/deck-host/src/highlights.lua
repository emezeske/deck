-- Runs in the embedded editor before any file opens. Only this editor gets
-- the palette: the owner's own Neovim keeps its colors.
--
-- Colors and their assignments follow the Dark+ theme of VS Code (MIT,
-- extensions/theme-defaults/themes/dark_plus.json and dark_vs.json).
-- Languages with a tree-sitter parser use the "@" groups. The rest use
-- Vim's syntax files, whose groups link to the shared ones ("Type").
-- A language's own group is listed only where Dark+ departs from that link.
local api = vim.api

local TEXT, COMMENT = "#D4D4D4", "#6A9955"
local KEYWORD, CONTROL = "#569CD6", "#C586C0"
local FUNCTION, TYPE = "#DCDCAA", "#4EC9B0"
local VARIABLE, CONSTANT = "#9CDCFE", "#4FC1FF"
local STRING, NUMBER = "#CE9178", "#B5CEA8"
local ESCAPE, REGEXP = "#D7BA7D", "#D16969"
local LABEL, TAG_BRACKET, LIST_MARK = "#C8C8C8", "#808080", "#6796E6"

local palette = {
    [TEXT] = {
        "Special", "Operator", "Delimiter", "@operator", "@punctuation", "@constructor",
        "@markup.raw.block",
        "rustAttribute", "rustDerive", "rustSigil", "rustMacroRepeatDelimiters",
        "cssBraces", "cssFunction", "cssFunctionComma", "javaScriptBraces",
        "yamlBlockCollectionItemStart",
    },
    [COMMENT] = {"Comment", "SpecialComment"},
    [KEYWORD] = {
        "Keyword", "StorageClass", "Structure", "Boolean", "Tag",
        "@boolean", "@constant.builtin", "@variable.builtin", "@type.builtin", "@tag",
        -- Dark+ gives C and C++ built-in types the color of keywords, unlike
        -- those of Rust, Python and TypeScript.
        "cType", "cOperator", "cConstant", "cppType", "cppModifier", "cppAccess", "cppCast",
        "cppOperator", "cppConstant",
        "rustSelf", "rustUnsafeKeyword",
        "pythonBoolean", "pythonConstant", "pythonOperator", "pythonFStringDelimiter",
        "javaScriptIdentifier", "javaScriptOperator",
        "typescriptVariable", "typescriptFuncKeyword", "typescriptInterfaceKeyword",
        "typescriptClassKeyword", "typescriptEnumKeyword", "typescriptAliasKeyword",
        "typescriptIdentifier", "typescriptOperator", "typescriptNull",
        "jsonNull", "yamlMappingKey", "yamlConstant", "cssImportant",
        "htmlTagName", "htmlSpecialTagName", "htmlSpecialChar", "xmlTagName", "xmlEndTag",
        "Changed",
    },
    [CONTROL] = {
        "Statement", "Conditional", "Repeat", "Exception", "Label",
        "PreProc", "Include", "Define", "Macro", "PreCondit",
        "@keyword.conditional", "@keyword.repeat", "@keyword.return", "@keyword.exception",
        "@keyword.import", "@keyword.directive", "@keyword.coroutine",
        "rustAwait", "typescriptImport", "typescriptExport",
    },
    [FUNCTION] = {
        "Function", "@function", "@function.builtin",
        "@lsp.type.function", "@lsp.type.method",
        "rustMacro", "rustAssert", "rustPanic", "pythonDecorator", "ps1Function",
    },
    [TYPE] = {
        "Type", "Typedef", "@type", "@module", "@module.builtin", "@attribute",
        "@lsp.type.class", "@lsp.type.struct",
        "rustIdentifier", "rustModPath", "rustEnumVariant", "rustLifetime",
        "pythonExceptions",
        "typescriptTypeReference", "typescriptInterfaceName", "typescriptClassName",
        "typescriptGlobal",
    },
    [VARIABLE] = {
        "Identifier", "@variable", "@property", "@tag.attribute",
        "@lsp.type.parameter", "@lsp.type.variable",
        "rustMacroVariable", "cmakeVariableValue",
        "typescriptMember", "typescriptVariableDeclaration", "typescriptCall",
        "typescriptFuncCallArg",
        "shDeref", "shDerefSimple", "shDerefVar", "shDerefPattern",
        "jsonKeyword", "tomlTable", "tomlTableArray", "cssProp", "htmlArg", "xmlAttrib",
    },
    [CONSTANT] = {"Constant", "@constant"},
    [STRING] = {
        "String", "Character", "@string", "@character", "@markup.raw", "@markup.link.label",
        "shQuote", "cssAttr", "cssColor", "cssMediaType", "Removed",
    },
    [NUMBER] = {"Number", "Float", "@number", "Added"},
    [ESCAPE] = {
        "SpecialChar", "@string.escape",
        "rustEscape", "pythonEscape", "jsonEscape", "javaScriptSpecial", "typescriptSpecial",
        "cssTagName", "cssClassName", "cssClassNameDot", "cssIdentifier", "cssPseudoClassId",
    },
    [REGEXP] = {"@string.regexp", "javaScriptRegexpString", "typescriptRegexpString"},
    [LABEL] = {"@label", "cUserLabel", "rustLabel"},
    [TAG_BRACKET] = {"@tag.delimiter", "htmlTag", "htmlEndTag", "xmlTag"},
    [LIST_MARK] = {"@markup.list"},
}
for color, groups in pairs(palette) do
    for _, group in ipairs(groups) do api.nvim_set_hl(0, group, {fg = color}) end
end
api.nvim_set_hl(0, "Normal", {fg = TEXT, bg = "#1E1E1E"})
api.nvim_set_hl(0, "Title", {fg = KEYWORD, bold = true})
api.nvim_set_hl(0, "@markup.heading", {fg = KEYWORD, bold = true})
api.nvim_set_hl(0, "@markup.strong", {fg = KEYWORD, bold = true})
api.nvim_set_hl(0, "@markup.italic", {fg = CONTROL, italic = true})

-- Vim's syntax files put these words in one group with words Dark+ colors
-- differently ("class" with "return"). A later keyword definition wins.
local words = {
    cpp = {
        "syntax keyword deckKeyword this friend",
        "syntax keyword deckKeyword class struct union typename namespace concept nextgroup=deckType skipwhite",
        "syntax keyword deckKeyword enum nextgroup=deckType,deckKeyword skipwhite",
        -- After "enum", this must leave "class" to the keyword above.
        [[syntax match deckType "\<\%(class\>\|struct\>\)\@!\h\w*" contained]],
        -- Parentheses and macros admit even "contained" groups unless these
        -- clusters exclude them, and would show every plain name as a type.
        "syntax cluster cParenGroup add=deckType",
        "syntax cluster cPreProcGroup add=deckType",
    },
    python = {
        "syntax keyword deckKeyword lambda global nonlocal None True False",
        "syntax keyword deckType bool bytes complex dict float frozenset int list object set str tuple type",
        -- Neovim before 0.12 has no group for a class's name. The strings and
        -- brackets there admit even "contained" groups, hence the lookbehind.
        "syntax keyword deckKeyword class nextgroup=deckClass skipwhite",
        [[syntax match deckClass "\%(\<class\s\+\)\@32<=\h\w*" contained]],
        "syntax keyword deckKeyword def nextgroup=pythonFunction skipwhite",
    },
    rust = {"syntax keyword deckControl return yield"},
}
-- Makes Vim's C and C++ syntax recognize function names.
vim.g.c_functions = 1
api.nvim_set_hl(0, "deckKeyword", {link = "Keyword"})
api.nvim_set_hl(0, "deckControl", {link = "Statement"})
api.nvim_set_hl(0, "deckType", {link = "Type"})
api.nvim_set_hl(0, "deckClass", {link = "Type"})
api.nvim_create_autocmd("Syntax", {
    pattern = vim.tbl_keys(words),
    callback = function(event)
        for _, command in ipairs(words[event.match]) do vim.cmd(command) end
    end,
})
