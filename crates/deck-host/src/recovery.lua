-- Runs in the embedded editor. Only the host writes the per-surface state.
local saved = ...
local api = vim.api
local channel = api.nvim_list_uis()[1].chan

-- Only this embedded editor gets the Deck palette.
api.nvim_set_hl(0, "Normal", {fg = "#D4D4D4", bg = "#1E1E1E"})
for color, groups in pairs({
    ["#569CD6"] = {"Keyword", "StorageClass", "Structure", "Type", "Boolean", "PreProc"},
    ["#C586C0"] = {"Conditional", "Repeat", "Exception", "Statement", "@keyword.return"},
    ["#DCDCAA"] = {"Function", "@function", "@function.call", "@lsp.type.function", "@lsp.type.method"},
    ["#4EC9B0"] = {"Typedef", "@type", "@lsp.type.class", "@lsp.type.struct"},
    ["#9CDCFE"] = {"Identifier", "@variable", "@lsp.type.parameter", "@lsp.type.variable"},
    ["#6A9955"] = {"Comment"},
    ["#CE9178"] = {"String", "Character"},
    ["#B5CEA8"] = {"Number", "Float"},
}) do
    for _, group in ipairs(groups) do api.nvim_set_hl(0, group, {fg = color}) end
end

local function viewport()
    vim.rpcnotify(channel, "deck_viewport", vim.fn.line("w0"), vim.fn.line("w$"), vim.fn.line("$"),
        vim.bo.buftype == "" and api.nvim_buf_get_name(0) or "")
end
api.nvim_create_autocmd({"WinScrolled", "WinEnter", "BufWinEnter", "BufEnter", "BufFilePost", "VimResized",
    "TextChanged", "TextChangedI"}, {callback = function() vim.schedule(viewport) end})
vim.schedule(viewport)
local positions, versions = {}, {}

local function version(path)
    local stat = vim.uv.fs_stat(path)
    if not stat then return false end
    return table.concat({stat.size, stat.mtime.sec, stat.mtime.nsec}, ":")
end

local function place(buffer)
    local position = positions[buffer]
    if not position then return end
    local row = math.min(position[1], api.nvim_buf_line_count(buffer))
    api.nvim_win_set_cursor(0, {row, position[2]})
end

local function restore(state)
    assert(state.version == 1, "Unknown Deck recovery format")
    -- ipairs silently skips a JSON object. Never replace a malformed
    -- buffer list with a checkpoint from a fresh editor.
    assert(vim.islist(state.buffers), "Invalid Deck recovery buffer list")
    local original = api.nvim_get_current_buf()
    local restored = {}
    local active
    for _, entry in ipairs(state.buffers) do
        assert(type(entry.path) == "string", "Invalid Deck recovery path")
        assert(entry.lines == nil or vim.islist(entry.lines), "Invalid Deck recovery lines")
        local buffer
        if entry.path == "" then
            buffer = api.nvim_create_buf(true, false)
        else
            buffer = vim.fn.bufadd(entry.path)
            -- Paths that became hard links can resolve to the same buffer.
            -- Keep both edits in the checkpoint until the paths are distinct.
            assert(not restored[buffer], "Deck recovery paths now share a buffer")
            restored[buffer] = true
            vim.fn.bufload(buffer)
            vim.bo[buffer].buflisted = true
        end
        if entry.lines then
            api.nvim_buf_set_lines(buffer, 0, -1, false, entry.lines)
            vim.bo[buffer].modified = true
            -- Loading today's file then overlaying yesterday's edits would
            -- defeat Neovim's own changed-on-disk warning at write time.
            if entry.path ~= "" and entry.version ~= version(entry.path) then
                vim.bo[buffer].readonly = true
                -- A path-length notification can stop startup at the
                -- hit-enter prompt. Warn when this buffer becomes visible.
                api.nvim_create_autocmd("BufEnter", {
                    buffer = buffer, once = true, callback = function()
                        local message = "File changed on disk. Recovered edits are read-only."
                        api.nvim_echo({{message:sub(1, vim.v.echospace), "WarningMsg"}}, true, {})
                    end,
                })
            end
            versions[buffer] = entry.version
        end
        positions[buffer] = entry.cursor
        if entry.active then active = buffer end
    end
    if active then
        api.nvim_set_current_buf(active)
        place(active)
        if original ~= active and api.nvim_buf_is_valid(original)
            and api.nvim_buf_get_name(original) == "" and not vim.bo[original].modified then
            api.nvim_buf_delete(original, {})
        end
    end
end

api.nvim_create_autocmd({"BufReadPost", "BufWritePost", "BufNewFile"}, {
    callback = function(event)
        versions[event.buf] = version(api.nvim_buf_get_name(event.buf))
    end,
})

-- Install the saver only after a successful restore, so a bad checkpoint
-- cannot be overwritten with an empty one.
if saved then restore(vim.json.decode(saved)) end

local function remember_cursor()
    positions[api.nvim_get_current_buf()] = api.nvim_win_get_cursor(0)
end

local function checkpoint()
    remember_cursor()
    local buffers = {}
    for _, buffer in ipairs(api.nvim_list_bufs()) do
        local options = vim.bo[buffer]
        if options.buflisted and options.buftype == "" then
            local entry = {
                path = api.nvim_buf_get_name(buffer),
                active = buffer == api.nvim_get_current_buf(),
                cursor = positions[buffer],
            }
            if options.modified then
                entry.lines = api.nvim_buf_get_lines(buffer, 0, -1, false)
                entry.version = versions[buffer]
            end
            table.insert(buffers, entry)
        end
    end
    vim.rpcnotify(channel, "deck_checkpoint", vim.json.encode({version = 1, buffers = buffers}))
end

api.nvim_create_autocmd("BufLeave", {callback = remember_cursor})
api.nvim_create_autocmd("BufWinEnter", {
    callback = function(event) place(event.buf) end,
})

-- Throttle instead of restarting a debounce timer on every key. A long
-- insert still has a recent recovery point if the host disappears.
local pending = false
api.nvim_create_autocmd({
    "BufEnter", "BufDelete", "BufFilePost", "BufWritePost", "TextChanged",
    "TextChangedI", "TextChangedP", "CursorMoved", "CursorMovedI", "InsertLeave",
}, {
    callback = function()
        if pending then return end
        pending = true
        vim.defer_fn(function()
            pending = false
            checkpoint()
        end, 150)
    end,
})
