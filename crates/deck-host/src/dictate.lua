-- Run the comparison and literal edit together on Neovim's main loop.
-- One active dictation per editor. A new capture invalidates a stale ticket.
local ticket, text = ...
local api = vim.api
local saved = vim.g.deck_dictation
if not text or (saved and saved.ticket == ticket) then
  vim.g.deck_dictation = nil
end
if api.nvim_get_mode().mode ~= "i" or not vim.bo.modifiable
    or vim.bo.readonly or vim.bo.buftype ~= "" or vim.fn.pumvisible() ~= 0 then
  return nil
end
local current = {
  ticket = ticket,
  buffer = api.nvim_get_current_buf(),
  window = api.nvim_get_current_win(),
  cursor = api.nvim_win_get_cursor(0),
  revision = api.nvim_buf_get_changedtick(0),
}
if not text then
  -- A second viewer can move away and return without editing the buffer.
  -- Replacing this group bounds the hooks even after a lost connection.
  api.nvim_create_autocmd({"ModeChanged", "WinLeave", "BufLeave", "CursorMovedI"}, {
    group = api.nvim_create_augroup("DeckDictation", {clear = true}),
    callback = function(event)
      if event.event == "CursorMovedI"
          and vim.deep_equal(api.nvim_win_get_cursor(0), current.cursor) then
        return
      end
      vim.g.deck_dictation = nil
      return true
    end,
  })
  vim.g.deck_dictation = current
elseif vim.deep_equal(saved, current) then
  local row, column = unpack(current.cursor)
  local lines = vim.split(text, "\n", { plain = true })
  api.nvim_buf_set_text(current.buffer, row - 1, column, row - 1, column, lines)
  api.nvim_win_set_cursor(current.window, {
    row + #lines - 1, (#lines == 1 and column or 0) + #lines[#lines],
  })
else
  return nil
end
return ticket
