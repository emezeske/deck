-- Only the working side is a listed buffer. Never give a snapshot a
-- filesystem path or include it in an editor recovery checkpoint.
local path, before, after = ...
local api = vim.api
local function snapshot(text, label)
    local buffer = api.nvim_create_buf(false, true)
    local lines = vim.split(text, "\r?\n")
    if lines[#lines] == "" then table.remove(lines) end
    api.nvim_buf_set_lines(buffer, 0, -1, false, lines)
    api.nvim_buf_set_name(buffer, "deck-diff://" .. buffer .. "/" .. label .. "/" .. vim.fn.fnamemodify(path, ":t"))
    local options = vim.bo[buffer]
    options.bufhidden = "wipe"
    options.filetype = vim.filetype.match({filename = path}) or ""
    options.modifiable = false
    options.readonly = true
    api.nvim_win_set_buf(0, buffer)
end
if after then
    snapshot(after, "after")
else
    assert(vim.fn.bufnr(path) == api.nvim_get_current_buf(), "editor changed files")
    -- Switching to an already active buffer skips Neovim's disk check.
    -- Git may have restored its contents since the last editor visit.
    if not vim.bo.modified then vim.cmd("checktime " .. api.nvim_get_current_buf()) end
    -- Isolate the comparison if the user already has a split layout.
    if #api.nvim_tabpage_list_wins(0) > 1 then vim.cmd("tab split") end
end
local working = api.nvim_get_current_win()
vim.cmd("leftabove vsplit")
local baseline = api.nvim_get_current_win()
snapshot(before, "before")
vim.cmd("diffthis")
api.nvim_set_current_win(working)
vim.cmd("diffthis")
vim.cmd("diffupdate")
-- The embedded editor can still have its startup grid (80 columns)
-- until the new tab receives its first layout from a viewer.
api.nvim_create_autocmd("VimResized", {
    once = true,
    callback = function()
        if api.nvim_win_is_valid(working) and api.nvim_win_is_valid(baseline)
            and vim.wo[working].diff and vim.wo[baseline].diff then
            api.nvim_win_call(working, function() vim.cmd("wincmd =") end)
        end
    end,
})
vim.cmd("normal! gg")
if vim.fn.diff_hlID(1, 1) == 0 then
    vim.cmd("silent! normal! ]c")
end
