local file, line, column = ...
local api = vim.api
local buffer = vim.fn.bufadd(file)
if buffer ~= api.nvim_get_current_buf() then
    api.nvim_cmd({cmd = "buffer", args = {tostring(buffer)}, mods = {hide = true}}, {})
end
vim.bo[buffer].buflisted = true
vim.fn.cursor(line, column)
vim.cmd.normal({args = {"zv"}, bang = true})
