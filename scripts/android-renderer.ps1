# The service outlives the Activity. Reuse Tao's process looper and close
# Dioxus's per-window edit socket on each Android window destruction.
# Keep Cargo's registry, manifests and lockfile intact. Recheck these patches
# against upstream before changing the pinned versions or source digests.

function Edit-N2kRendererSource([string]$Path, [string]$Source) {
    switch ($Path) {
        'src\platform_impl\android\ndk_glue.rs' {
            # Wry still needs setup() to bind the new Activity on every create.
            return $Source.Replace('  let logpipe = {', @'
  if LOOPER.lock().unwrap().is_some() {
    return;
  }

  let logpipe = {
'@)
        }
        'src\platform_impl\android\mod.rs' {
            # MonitorHandle::size runs on the persistent renderer thread.
            # Its JNI locals otherwise retain every old Activity via WindowMetrics.
            return $Source.Replace('      PhysicalSize::new(width as u32, height as u32)', @'
      env.delete_local_ref(rect).unwrap();
      env.delete_local_ref(metrics).unwrap();
      PhysicalSize::new(width as u32, height as u32)
'@)
        }
        'src\app.rs' {
            $window = '    pub fn window_destroyed(&mut self, id: WindowId) {'
            return $Source.Replace($window + [char]10 + '        self.webviews.remove(&id);', @'
    pub fn window_destroyed(&mut self, id: WindowId) {
        if let Some(view) = self.webviews.remove(&id) {
            view.edits.wry_queue.close();
        }
'@)
        }
        'src\edits.rs' {
            # The GUI may retain queue references past window destruction.
            # Dropping the sender wakes recv(); shutdown also wakes a worker
            # awaiting an acknowledgement on the old WebView's socket.
            $Source = $Source.Replace('impl WryQueue {', @'
impl Drop for WryQueueInner {
    fn drop(&mut self) {
        self.close();
    }
}

impl WryQueueInner {
    fn close(&self) {
        let old = self.websocket.connections.write().unwrap().remove(&self.location.webview_id);
        if let Some(WebviewConnectionState::Connected { socket, .. }) = old {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl WryQueue {
    pub(crate) fn close(&self) {
        self.inner.borrow().close();
    }

'@)
            # Only create_queue may allocate an ID. A late handshake, edit
            # or worker exit must never recreate a destroyed window's slot.
            $Source = $Source.Replace('        let server = self.current_location.clone();', @'
        self.connections.write().unwrap().entry(webview_id).or_default();
        let server = self.current_location.clone();
'@)
            $Source = $Source.Replace('        let connection = connections_mut.entry(webview).or_default();', @'
        let Some(connection) = connections_mut.get_mut(&webview) else {
            return oneshot::channel().1;
        };
'@)
            $Source = $Source.Replace('        edits_outgoing: std::sync::mpsc::Sender<MsgPair>,', @'
        edits_outgoing: std::sync::mpsc::Sender<MsgPair>,
        socket: TcpStream,
'@)
            $Source = $Source.Replace('Connected { edits_outgoing } =>', 'Connected { edits_outgoing, .. } =>')
            # A swipe can disconnect the client during the handshake. Keep
            # the shared listener alive for the next Activity in that case.
            $send = '            .send(tungstenite::Message::Text(hex_encoded_server_key.into()))'
            $Source = $Source.Replace('        websocket' + [char]10 + $send + [char]10 + '            .unwrap();', @'
        if websocket.send(tungstenite::Message::Text(hex_encoded_server_key.into())).is_err() {
            return;
        }
'@)
            $worker = '        let connections_ = connections.clone();' + [char]10 + '        // Spawn a task to handle the websocket connection'
            $Source = $Source.Replace($worker, @'
        let Ok(socket) = websocket.get_ref().try_clone() else { return };
        {
            let mut slots = connections.write().unwrap();
            let Some(slot) = slots.get_mut(&location.webview_id) else { return };
            let WebviewConnectionState::Pending { pending } = slot else { return };
            for pair in pending.drain(..) {
                let _ = edits_outgoing.send(pair);
            }
            *slot = WebviewConnectionState::Connected { edits_outgoing, socket };
        }
'@)
            $start = $Source.IndexOf('            connections_', [StringComparison]::Ordinal)
            $end = $Source.IndexOf('    pub(crate) fn create_queue(', [StringComparison]::Ordinal)
            return $Source.Substring(0, $start) + @'
            if let Some(slot) = connections.write().unwrap().get_mut(&location.webview_id) {
                *slot = connection;
            }
        });
    }


'@ + $Source.Substring($end)
        }
        default { throw "Unknown renderer source $Path" }
    }
}

function Get-N2kAndroidRendererConfig([string]$Workspace, [switch]$Offline) {
    $arguments = @('metadata', '--locked', '--format-version', '1', '--filter-platform', 'x86_64-linux-android')
    if ($Offline) { $arguments += '--offline' }
    $metadata = & cargo @arguments
    if ($LASTEXITCODE -ne 0) { throw 'Cannot resolve Android renderer sources.' }
    $packages = ($metadata | ConvertFrom-Json).packages
    $sources = [ordered]@{
        'tao-0.34.8' = @{
            'src\platform_impl\android\ndk_glue.rs' = '0187E0A7EE421368AA293847D9D6706E4EF86FAD8A46FE0D075A80CEE65943D2'
            'src\platform_impl\android\mod.rs' = 'F1F06B1B600CBB75A0146540043D61EF49ECCFEDEA8B8524EF2F758AF176CED9'
        }
        'dioxus-desktop-0.7.10' = @{
            'src\app.rs' = '429E9E6A1DB4C5570B914E0E3FF4406B40BEF9F8E2015EE51A3ED903BB7F3633'
            'src\edits.rs' = '8AFF0AAA66C0928D4CAC241F0D4D168FC91206CF0A7EAD58C3300B8757720458'
        }
    }
    $paths = foreach ($id in $sources.Keys) {
        $pkg = @($packages | Where-Object {
            ($_.name + '-' + $_.version) -eq $id -and $_.source -eq 'registry+https://github.com/rust-lang/crates.io-index'
        })
        if ($pkg.Count -ne 1) { throw "Review the Android renderer fix for the new version of $id." }
        $source = Split-Path -Parent $pkg[0].manifest_path
        $relative = "target/android-renderer/$id"
        $destination = Join-Path $Workspace $relative
        $patches = $sources[$id]
        foreach ($path in $patches.Keys) {
            if ((Get-FileHash -LiteralPath (Join-Path $source $path)).Hash -ne $patches[$path]) {
                throw "Unexpected $id/$path. Review the Android renderer fix."
            }
        }
        # Avoid touching timestamps on incremental builds.
        foreach ($file in Get-ChildItem -LiteralPath $source -File -Recurse -Force) {
            $path = $file.FullName.Substring($source.Length + 1)
            $dest = Join-Path $destination $path
            if (![IO.File]::Exists($dest)) { [void][IO.Directory]::CreateDirectory((Split-Path -Parent $dest)) }
            if ($patches.ContainsKey($path)) {
                $text = Edit-N2kRendererSource $path ([IO.File]::ReadAllText($file.FullName))
                if (![IO.File]::Exists($dest) -or [IO.File]::ReadAllText($dest) -cne $text) {
                    [IO.File]::WriteAllText($dest, $text, [Text.UTF8Encoding]::new($false))
                }
            } elseif (![IO.File]::Exists($dest) -or (Get-FileHash -LiteralPath $dest).Hash -ne (Get-FileHash -LiteralPath $file.FullName).Hash) {
                [IO.File]::Copy($file.FullName, $dest, $true)
            }
        }
        "'$relative'"
    }
    return 'paths=[' + ($paths -join ',') + ']'
}
