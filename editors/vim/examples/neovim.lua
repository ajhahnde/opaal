-- Load this example from your personal init.lua with an absolute server path.
return function(server)
  vim.o.exrc = false
  vim.o.modeline = false

  if type(server) ~= 'string' or not vim.startswith(server, '/')
    or vim.fn.executable(server) ~= 1 then
    vim.notify('OPAAL: supply an absolute language server executable path', vim.log.levels.WARN)
    return
  end

  local linux = vim.fn.has('linux') == 1
  local cmd = { server }
  if linux then
    cmd[2] = '--discover-project'
  end
  local shutdown_timeout = 1500

  vim.lsp.config('opaal', {
    cmd = function(dispatchers)
      local rpc = vim.lsp.rpc.start(cmd, dispatchers, { detached = false })
      local request = rpc.request
      -- Neovim reports an initialize error but leaves the server running.
      rpc.request = function(method, params, callback, notify_reply)
        if method ~= 'initialize' then
          return request(method, params, callback, notify_reply)
        end
        return request(method, params, function(err, result)
          if err then
            rpc.terminate()
            vim.notify('OPAAL language server initialization failed: ' .. err.message, vim.log.levels.ERROR)
            return
          end
          callback(err, result)
        end, notify_reply)
      end
      return rpc
    end,
    filetypes = { 'opaal' },
    root_markers = { 'opaal.toml' },
    exit_timeout = vim.fn.has('nvim-0.12') == 1 and shutdown_timeout or nil,
    flags = { exit_timeout = shutdown_timeout },
    before_init = function(params, config)
      if not linux and config.root_dir then
        local manifest = vim.fs.joinpath(config.root_dir, 'opaal.toml')
        params.initializationOptions = { opaal = { projectManifest = vim.uri_from_fname(manifest) } }
      end
    end,
    reuse_client = function(client, config)
      return client.name == config.name
        and not client:is_stopped()
        and client.root_dir == config.root_dir
    end,
  })
  vim.lsp.enable('opaal')
end
