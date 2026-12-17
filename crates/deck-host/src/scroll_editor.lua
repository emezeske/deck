local target = ...
local total = vim.api.nvim_buf_line_count(0)
local top = math.min(total, math.max(1, target))
local view = vim.fn.winsaveview()
local height = vim.api.nvim_win_get_height(0)
if view.lnum < top or view.lnum >= top + height then
    view.lnum = math.min(total, top + math.floor(height / 2))
    view.col = 0
end
view.topline, view.topfill, view.skipcol = top, 0, 0
vim.fn.winrestview(view)
