#[cfg(not(windows))]
fn main() {
    println!("ConPTY test only runs on Windows");
}

#[cfg(windows)]
fn main() {
    windows_impl::run();
}

#[cfg(windows)]
mod windows_impl {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use windows::core::{HSTRING, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_NONE, OPEN_EXISTING,
        PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND,
    };
    use windows::Win32::System::Console::{
        ClosePseudoConsole, CreatePseudoConsole, COORD, HPCON, PSEUDOCONSOLE_INHERIT_CURSOR,
    };
    use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Pipes::{
        CreateNamedPipeW, CreatePipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::Win32::System::SystemInformation::{GetVersionExW, OSVERSIONINFOW};
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessW, DeleteProcThreadAttributeList,
        InitializeProcThreadAttributeList, UpdateProcThreadAttribute, WaitForSingleObject,
        CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW,
    };

    // PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE
    const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x00020016;

    static PIPE_COUNTER: AtomicUsize = AtomicUsize::new(0);

    pub fn run() {
        print_windows_version();
        print_parent_handles();
        println!();

        // Test each pipe approach both with and without STARTF_USESTDHANDLES.
        // The flag prevents the kernel from duplicating the parent's redirected
        // stdout/stderr to the child, which can bypass ConPTY pipes entirely.
        for use_std_handles in [false, true] {
            let flag_label = if use_std_handles {
                " + STARTF_USESTDHANDLES"
            } else {
                ""
            };

            println!("=== Approach A: Anonymous pipes{} ===", flag_label);
            run_approach_a(false, use_std_handles);
            println!();

            println!(
                "=== Approach A2: Anonymous pipes + INHERIT_CURSOR{} ===",
                flag_label
            );
            run_approach_a(true, use_std_handles);
            println!();

            println!(
                "=== Approach B: Named pipes (overlapped ConPTY side){} ===",
                flag_label
            );
            run_approach_b(use_std_handles);
            println!();

            println!(
                "=== Approach C: Named pipes (overlapped both){} ===",
                flag_label
            );
            run_approach_c(use_std_handles);
            println!();
        }

        // Test D: Exact xs pattern -- wraps pipe handles in std::fs::File
        // and reads via File::read() instead of raw ReadFile.
        println!("=== Approach D: Anonymous pipes + std::fs::File (xs pattern) + STARTF_USESTDHANDLES ===");
        run_approach_d();
        println!();

        println!("=== All approaches complete ===");
    }

    fn print_windows_version() {
        unsafe {
            let mut info: OSVERSIONINFOW = std::mem::zeroed();
            info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
            #[allow(deprecated)]
            let result = GetVersionExW(&mut info);
            if result.is_ok() {
                println!(
                    "Windows version: {}.{}.{}",
                    info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber
                );
            } else {
                println!("Windows version: could not determine");
            }
        }
    }

    fn print_parent_handles() {
        // Show whether our own stdout/stderr are redirected (as they would be in CI).
        unsafe {
            use windows::Win32::System::Console::{
                GetConsoleMode, GetStdHandle, CONSOLE_MODE, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
            };
            for (name, id) in [("stdout", STD_OUTPUT_HANDLE), ("stderr", STD_ERROR_HANDLE)] {
                match GetStdHandle(id) {
                    Ok(h) if h.is_invalid() || h.0.is_null() => {
                        println!("Parent {}: INVALID/NULL", name);
                    }
                    Ok(h) => {
                        let mut mode = CONSOLE_MODE::default();
                        if GetConsoleMode(h, &mut mode).is_ok() {
                            println!("Parent {}: console handle (mode=0x{:x})", name, mode.0);
                        } else {
                            println!("Parent {}: redirected (not a console)", name);
                        }
                    }
                    Err(e) => println!("Parent {}: error {:?}", name, e),
                }
            }
        }
    }

    // -------------------------------------------------------------------------
    // Approach A: Anonymous pipes
    // -------------------------------------------------------------------------
    fn run_approach_a(inherit_cursor: bool, use_std_handles: bool) {
        unsafe {
            // Create pipes for ConPTY input (we write, ConPTY reads)
            let mut pty_input_read = HANDLE::default();
            let mut pty_input_write = HANDLE::default();
            if CreatePipe(&mut pty_input_read, &mut pty_input_write, None, 0).is_err() {
                println!("CreatePipe (input): FAILED - {:?}", GetLastError());
                return;
            }
            println!("CreatePipe (input): ok");

            // Create pipes for ConPTY output (ConPTY writes, we read)
            let mut pty_output_read = HANDLE::default();
            let mut pty_output_write = HANDLE::default();
            if CreatePipe(&mut pty_output_read, &mut pty_output_write, None, 0).is_err() {
                println!("CreatePipe (output): FAILED - {:?}", GetLastError());
                return;
            }
            println!("CreatePipe (output): ok");

            let size = COORD { X: 120, Y: 30 };
            let flags = if inherit_cursor {
                PSEUDOCONSOLE_INHERIT_CURSOR
            } else {
                0
            };

            let hpc = match CreatePseudoConsole(size, pty_input_read, pty_output_write, flags) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreatePseudoConsole: FAILED - {:?}", e);
                    return;
                }
            };
            println!("CreatePseudoConsole: ok (flags=0x{:x})", flags);

            let _ = CloseHandle(pty_input_read);
            let _ = CloseHandle(pty_output_write);

            run_with_handles(hpc, pty_input_write, pty_output_read, use_std_handles);
        }
    }

    // -------------------------------------------------------------------------
    // Approach B: Named pipes with FILE_FLAG_OVERLAPPED on ConPTY side only
    // -------------------------------------------------------------------------
    fn run_approach_b(use_std_handles: bool) {
        unsafe {
            let n = PIPE_COUNTER.fetch_add(1, Ordering::SeqCst);
            let pid = std::process::id();

            // --- Input pipe: we are the server (outbound), ConPTY is the client ---
            let input_name = format!(r"\\.\pipe\conpty_test_in_{}_{}", pid, n);
            let input_name_w = HSTRING::from(&input_name);
            let input_server = CreateNamedPipeW(
                PCWSTR(input_name_w.as_ptr()),
                PIPE_ACCESS_OUTBOUND, // we write
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            );
            if input_server == INVALID_HANDLE_VALUE {
                println!(
                    "CreateNamedPipeW (input server): FAILED - {:?}",
                    GetLastError()
                );
                return;
            }
            // Client side with FILE_FLAG_OVERLAPPED for ConPTY
            let input_client = match CreateFileW(
                PCWSTR(input_name_w.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreateFileW (input client): FAILED - {:?}", e);
                    let _ = CloseHandle(input_server);
                    return;
                }
            };
            println!("Named pipe (input): ok - {}", input_name);

            // --- Output pipe: we are the server (inbound), ConPTY is the client ---
            let output_name = format!(r"\\.\pipe\conpty_test_out_{}_{}", pid, n);
            let output_name_w = HSTRING::from(&output_name);
            let output_server = CreateNamedPipeW(
                PCWSTR(output_name_w.as_ptr()),
                PIPE_ACCESS_INBOUND, // we read
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            );
            if output_server == INVALID_HANDLE_VALUE {
                println!(
                    "CreateNamedPipeW (output server): FAILED - {:?}",
                    GetLastError()
                );
                let _ = CloseHandle(input_server);
                let _ = CloseHandle(input_client);
                return;
            }
            // Client side with FILE_FLAG_OVERLAPPED for ConPTY
            let output_client = match CreateFileW(
                PCWSTR(output_name_w.as_ptr()),
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreateFileW (output client): FAILED - {:?}", e);
                    let _ = CloseHandle(input_server);
                    let _ = CloseHandle(input_client);
                    let _ = CloseHandle(output_server);
                    return;
                }
            };
            println!("Named pipe (output): ok - {}", output_name);

            let size = COORD { X: 120, Y: 30 };
            // ConPTY gets the client (overlapped) ends
            let hpc = match CreatePseudoConsole(size, input_client, output_client, 0) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreatePseudoConsole: FAILED - {:?}", e);
                    return;
                }
            };
            println!("CreatePseudoConsole: ok");

            let _ = CloseHandle(input_client);
            let _ = CloseHandle(output_client);

            run_with_handles(hpc, input_server, output_server, use_std_handles);
        }
    }

    // -------------------------------------------------------------------------
    // Approach C: Named pipes with FILE_FLAG_OVERLAPPED on BOTH ends
    // -------------------------------------------------------------------------
    fn run_approach_c(use_std_handles: bool) {
        unsafe {
            let n = PIPE_COUNTER.fetch_add(1, Ordering::SeqCst);
            let pid = std::process::id();

            // --- Input pipe ---
            let input_name = format!(r"\\.\pipe\conpty_test_cin_{}_{}", pid, n);
            let input_name_w = HSTRING::from(&input_name);
            let input_server = CreateNamedPipeW(
                PCWSTR(input_name_w.as_ptr()),
                PIPE_ACCESS_OUTBOUND
                    | FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED.0),
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            );
            if input_server == INVALID_HANDLE_VALUE {
                println!(
                    "CreateNamedPipeW (input server overlapped): FAILED - {:?}",
                    GetLastError()
                );
                return;
            }
            let input_client = match CreateFileW(
                PCWSTR(input_name_w.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreateFileW (input client overlapped): FAILED - {:?}", e);
                    let _ = CloseHandle(input_server);
                    return;
                }
            };
            println!("Named pipe (input, both overlapped): ok - {}", input_name);

            // --- Output pipe ---
            let output_name = format!(r"\\.\pipe\conpty_test_cout_{}_{}", pid, n);
            let output_name_w = HSTRING::from(&output_name);
            let output_server = CreateNamedPipeW(
                PCWSTR(output_name_w.as_ptr()),
                PIPE_ACCESS_INBOUND
                    | FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED.0),
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                None,
            );
            if output_server == INVALID_HANDLE_VALUE {
                println!(
                    "CreateNamedPipeW (output server overlapped): FAILED - {:?}",
                    GetLastError()
                );
                let _ = CloseHandle(input_server);
                let _ = CloseHandle(input_client);
                return;
            }
            let output_client = match CreateFileW(
                PCWSTR(output_name_w.as_ptr()),
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreateFileW (output client overlapped): FAILED - {:?}", e);
                    let _ = CloseHandle(input_server);
                    let _ = CloseHandle(input_client);
                    let _ = CloseHandle(output_server);
                    return;
                }
            };
            println!(
                "Named pipe (output, both overlapped): ok - {}",
                output_name
            );

            let size = COORD { X: 120, Y: 30 };
            let hpc = match CreatePseudoConsole(size, input_client, output_client, 0) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreatePseudoConsole: FAILED - {:?}", e);
                    return;
                }
            };
            println!("CreatePseudoConsole: ok");

            let _ = CloseHandle(input_client);
            let _ = CloseHandle(output_client);

            run_with_handles_overlapped(hpc, input_server, output_server, use_std_handles);
        }
    }

    // -------------------------------------------------------------------------
    // Approach D: Replicate xs's exact pattern
    //   - Anonymous pipes (CreatePipe)
    //   - STARTF_USESTDHANDLES
    //   - Wrap pipe handles in std::fs::File via OwnedHandle::from_raw_handle
    //   - Read using File::read() in a spawned std::thread
    //   - Also uses &hpcon pointer (not hpc.0) for UpdateProcThreadAttribute
    // -------------------------------------------------------------------------
    fn run_approach_d() {
        unsafe {
            use std::ffi::c_void;
            use std::io::Read;
            use std::os::windows::io::{FromRawHandle, RawHandle};
            use windows::Win32::System::Threading::TerminateProcess;

            // Create anonymous pipes
            let mut input_read = HANDLE::default();
            let mut input_write = HANDLE::default();
            if CreatePipe(&mut input_read, &mut input_write, None, 0).is_err() {
                println!("CreatePipe (input): FAILED");
                return;
            }
            let mut output_read = HANDLE::default();
            let mut output_write = HANDLE::default();
            if CreatePipe(&mut output_read, &mut output_write, None, 0).is_err() {
                println!("CreatePipe (output): FAILED");
                return;
            }

            let size = COORD { X: 80, Y: 24 };
            let hpcon = match CreatePseudoConsole(size, input_read, output_write, 0) {
                Ok(h) => h,
                Err(e) => {
                    println!("CreatePseudoConsole: FAILED - {:?}", e);
                    return;
                }
            };
            let _ = CloseHandle(input_read);
            let _ = CloseHandle(output_write);

            // Set up proc thread attribute list (xs-style: &hpcon pointer)
            let mut attr_size: usize = 0;
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut attr_size);
            let mut attr_buf = vec![0u8; attr_size];
            let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_mut_ptr() as *mut _);
            if let Err(e) =
                InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size)
            {
                println!("InitializeProcThreadAttributeList: FAILED - {:?}", e);
                return;
            }

            // CORRECT: pass hpcon.0 (the inner pointer value) directly.
            // WRONG was: Some(&hpcon as *const HPCON as *const c_void)
            // which passes a pointer-to-pointer (double indirection).
            if let Err(e) = UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                Some(hpcon.0 as *const c_void),
                std::mem::size_of::<HPCON>(),
                None,
                None,
            ) {
                println!("UpdateProcThreadAttribute: FAILED - {:?}", e);
                return;
            }

            let startup_info = STARTUPINFOEXW {
                StartupInfo: STARTUPINFOW {
                    cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                    dwFlags: STARTF_USESTDHANDLES,
                    ..Default::default()
                },
                lpAttributeList: attr_list,
            };

            let mut cmd_wide: Vec<u16> = "cmd.exe\0".encode_utf16().collect();
            let mut pi = PROCESS_INFORMATION::default();

            if let Err(e) = CreateProcessW(
                None,
                Some(PWSTR(cmd_wide.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT,
                None,
                None,
                &startup_info.StartupInfo,
                &mut pi,
            ) {
                println!("CreateProcessW: FAILED - {:?}", e);
                return;
            }

            DeleteProcThreadAttributeList(attr_list);
            println!("Process spawned: ok (pid: {})", pi.dwProcessId);

            // Wrap in std::fs::File (exactly as xs does)
            let reader = std::fs::File::from(std::os::windows::io::OwnedHandle::from_raw_handle(
                output_read.0 as RawHandle,
            ));
            let writer_file =
                std::fs::File::from(std::os::windows::io::OwnedHandle::from_raw_handle(
                    input_write.0 as RawHandle,
                ));

            // Reader thread using File::read (exactly as xs's recv_handle does)
            let reader_thread = std::thread::spawn(move || {
                let mut reader = reader;
                let mut all_output = Vec::new();
                let mut read_count = 0u32;
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            read_count += 1;
                            all_output.extend_from_slice(&buf[..n]);
                        }
                        Err(e) => {
                            println!("  File::read error: {:?}", e);
                            break;
                        }
                    }
                }
                (all_output, read_count)
            });

            // Write "echo hello" after a brief pause (using File::write)
            std::thread::sleep(Duration::from_millis(500));
            {
                use std::io::Write;
                let mut w = writer_file;
                match w.write_all(b"echo hello\r\n") {
                    Ok(()) => println!("Wrote input via File::write: ok"),
                    Err(e) => println!("File::write: FAILED - {:?}", e),
                }
                let _ = w.flush();
                // Drop writer to avoid keeping pipe open
            }

            println!("Waiting 5s for output...");
            std::thread::sleep(Duration::from_secs(5));

            // Kill process + close pseudoconsole to force EOF
            let _ = TerminateProcess(pi.hProcess, 1);
            ClosePseudoConsole(hpcon);

            match reader_thread.join() {
                Ok((all_output, read_count)) => {
                    println!("Read operations: {}", read_count);
                    let text = String::from_utf8_lossy(&all_output);
                    if text.contains("hello") {
                        println!("PASS: found 'hello' in output");
                    } else {
                        println!("FAIL: 'hello' not found in output");
                    }
                    print_output(&all_output);
                }
                Err(_) => println!("Reader thread panicked"),
            }

            let _ = WaitForSingleObject(pi.hProcess, 2000);
            let _ = CloseHandle(pi.hProcess);
            let _ = CloseHandle(pi.hThread);
        }
    }

    // -------------------------------------------------------------------------
    // Common: spawn process attached to pseudo console
    // -------------------------------------------------------------------------
    unsafe fn spawn_in_pty(
        hpc: HPCON,
        use_std_handles: bool,
    ) -> Option<PROCESS_INFORMATION> {
        let mut attr_size: usize = 0;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut attr_size);
        let attr_buf = vec![0u8; attr_size];
        let attr_list = LPPROC_THREAD_ATTRIBUTE_LIST(attr_buf.as_ptr() as *mut _);
        if let Err(e) = InitializeProcThreadAttributeList(Some(attr_list), 1, None, &mut attr_size)
        {
            println!("InitializeProcThreadAttributeList: FAILED - {:?}", e);
            return None;
        }

        if let Err(e) = UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            Some(hpc.0 as *const _),
            std::mem::size_of::<HPCON>(),
            None,
            None,
        ) {
            println!("UpdateProcThreadAttribute: FAILED - {:?}", e);
            DeleteProcThreadAttributeList(attr_list);
            return None;
        }

        // STARTF_USESTDHANDLES with null handles prevents the kernel from
        // duplicating the parent's redirected stdout/stderr to the child,
        // which would bypass the pseudoconsole pipes entirely.
        let startup_info = STARTUPINFOEXW {
            StartupInfo: STARTUPINFOW {
                cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
                dwFlags: if use_std_handles {
                    STARTF_USESTDHANDLES
                } else {
                    Default::default()
                },
                ..Default::default()
            },
            lpAttributeList: attr_list,
        };

        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        let mut cmd: Vec<u16> = "cmd.exe\0".encode_utf16().collect();

        println!(
            "  dwFlags: 0x{:x} (STARTF_USESTDHANDLES={})",
            startup_info.StartupInfo.dwFlags.0, use_std_handles
        );

        let result = CreateProcessW(
            None,
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            false,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            None,
            None,
            &startup_info.StartupInfo,
            &mut pi,
        );

        std::mem::forget(attr_buf);

        if let Err(e) = result {
            println!("CreateProcessW: FAILED - {:?}", e);
            DeleteProcThreadAttributeList(attr_list);
            return None;
        }
        println!("Process spawned: ok (pid: {})", pi.dwProcessId);
        Some(pi)
    }

    fn print_output(all_output: &[u8]) {
        let total_bytes = all_output.len();
        println!("Total bytes read: {}", total_bytes);
        if total_bytes > 0 {
            let text = String::from_utf8_lossy(all_output);
            println!("Output (lossy UTF-8):");
            for line in text.lines() {
                println!("  | {}", line);
            }
            println!("Output (hex, first 256 bytes):");
            let show = std::cmp::min(total_bytes, 256);
            print!("  ");
            for (i, b) in all_output[..show].iter().enumerate() {
                print!("{:02x} ", b);
                if (i + 1) % 32 == 0 {
                    println!();
                    print!("  ");
                }
            }
            println!();
        } else {
            println!("No output received.");
        }
    }

    // -------------------------------------------------------------------------
    // Common: spawn process and read output (synchronous handles)
    //
    // Strategy: spawn a reader thread that loops on blocking ReadFile, then
    // after the timeout kill the process and close the pseudoconsole to force
    // EOF on the pipe, then join the reader thread.
    // -------------------------------------------------------------------------
    unsafe fn run_with_handles(
        hpc: HPCON,
        input_write: HANDLE,
        output_read: HANDLE,
        use_std_handles: bool,
    ) {
        use windows::Win32::System::Threading::TerminateProcess;

        let pi = match spawn_in_pty(hpc, use_std_handles) {
            Some(pi) => pi,
            None => return,
        };

        // Spawn reader thread that loops until pipe breaks
        let read_handle_val = output_read.0 as usize;
        let reader = std::thread::spawn(move || {
            unsafe {
                let h = HANDLE(read_handle_val as *mut _);
                let mut all_output = Vec::new();
                let mut read_count = 0u32;
                loop {
                    let mut buf = [0u8; 4096];
                    let mut bytes_read: u32 = 0;
                    match ReadFile(h, Some(&mut buf), Some(&mut bytes_read), None) {
                        Ok(()) if bytes_read > 0 => {
                            read_count += 1;
                            all_output.extend_from_slice(&buf[..bytes_read as usize]);
                        }
                        _ => break,
                    }
                }
                (all_output, read_count)
            }
        });

        // Wait for shell to start, then write command
        std::thread::sleep(Duration::from_millis(500));
        let input = b"echo hello\r\n";
        let mut written: u32 = 0;
        match WriteFile(input_write, Some(input), Some(&mut written), None) {
            Ok(()) => println!("Wrote input: ok ({} bytes)", written),
            Err(e) => println!("WriteFile: FAILED - {:?}", e),
        }

        // Wait for output with timeout
        println!("Waiting 5s for output...");
        std::thread::sleep(Duration::from_secs(5));

        // Force cleanup: kill process + close pseudoconsole -> pipe gets EOF
        let _ = TerminateProcess(pi.hProcess, 1);
        let _ = CloseHandle(input_write);
        ClosePseudoConsole(hpc);

        match reader.join() {
            Ok((all_output, read_count)) => {
                println!("Read operations: {}", read_count);
                let text = String::from_utf8_lossy(&all_output);
                if text.contains("hello") {
                    println!("PASS: found 'hello' in output");
                } else {
                    println!("FAIL: 'hello' not found in output");
                }
                print_output(&all_output);
            }
            Err(_) => println!("Reader thread panicked"),
        }

        let _ = CloseHandle(output_read);
        let _ = WaitForSingleObject(pi.hProcess, 2000);
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
    }

    // -------------------------------------------------------------------------
    // Common: spawn process and read output (overlapped handles -- approach C)
    //
    // Same strategy as synchronous: reader thread loops, main thread kills
    // after timeout.
    // -------------------------------------------------------------------------
    unsafe fn run_with_handles_overlapped(
        hpc: HPCON,
        input_write: HANDLE,
        output_read: HANDLE,
        use_std_handles: bool,
    ) {
        use windows::Win32::System::Threading::TerminateProcess;

        let pi = match spawn_in_pty(hpc, use_std_handles) {
            Some(pi) => pi,
            None => return,
        };

        // Spawn reader thread with overlapped I/O
        let read_handle_val = output_read.0 as usize;
        let reader = std::thread::spawn(move || {
            unsafe {
                let h = HANDLE(read_handle_val as *mut _);
                let mut all_output = Vec::new();
                let mut read_count = 0u32;

                loop {
                    let read_event = CreateEventW(None, true, false, None).unwrap();
                    let mut ovl: OVERLAPPED = std::mem::zeroed();
                    ovl.hEvent = read_event;

                    let mut buf = [0u8; 4096];
                    let mut bytes_read: u32 = 0;

                    let result =
                        ReadFile(h, Some(&mut buf), Some(&mut bytes_read), Some(&mut ovl));

                    match result {
                        Ok(()) if bytes_read > 0 => {
                            read_count += 1;
                            all_output.extend_from_slice(&buf[..bytes_read as usize]);
                        }
                        Ok(()) => {
                            // Might be pending (0 bytes completed immediately)
                            let wait = WaitForSingleObject(read_event, 10000);
                            if wait == WAIT_OBJECT_0 {
                                let mut transferred: u32 = 0;
                                if GetOverlappedResult(h, &ovl, &mut transferred, false)
                                    .is_ok()
                                    && transferred > 0
                                {
                                    read_count += 1;
                                    all_output
                                        .extend_from_slice(&buf[..transferred as usize]);
                                } else {
                                    let _ = CloseHandle(read_event);
                                    break;
                                }
                            } else {
                                let _ = CloseHandle(read_event);
                                break;
                            }
                        }
                        Err(_) => {
                            let err = GetLastError();
                            if err.0 == 997 {
                                // ERROR_IO_PENDING -- wait up to 10s (will be killed sooner)
                                let wait = WaitForSingleObject(read_event, 10000);
                                if wait == WAIT_OBJECT_0 {
                                    let mut transferred: u32 = 0;
                                    if GetOverlappedResult(h, &ovl, &mut transferred, false)
                                        .is_ok()
                                        && transferred > 0
                                    {
                                        read_count += 1;
                                        all_output.extend_from_slice(
                                            &buf[..transferred as usize],
                                        );
                                    } else {
                                        let _ = CloseHandle(read_event);
                                        break;
                                    }
                                } else {
                                    let _ = CloseHandle(read_event);
                                    break;
                                }
                            } else {
                                let _ = CloseHandle(read_event);
                                break;
                            }
                        }
                    }

                    let _ = CloseHandle(read_event);
                }

                (all_output, read_count)
            }
        });

        // Wait for shell to start, then write command
        std::thread::sleep(Duration::from_millis(500));
        let input = b"echo hello\r\n";
        let mut written: u32 = 0;
        let write_event = CreateEventW(None, true, false, None).unwrap();
        let mut write_ovl: OVERLAPPED = std::mem::zeroed();
        write_ovl.hEvent = write_event;
        match WriteFile(
            input_write,
            Some(input),
            Some(&mut written),
            Some(&mut write_ovl),
        ) {
            Ok(()) => println!("Wrote input: ok ({} bytes)", written),
            Err(_) => {
                let err = GetLastError();
                if err.0 == 997 {
                    let _ = WaitForSingleObject(write_event, 5000);
                    println!("Wrote input: ok (async)");
                } else {
                    println!("WriteFile: FAILED - {:?}", err);
                }
            }
        }
        let _ = CloseHandle(write_event);

        // Wait for output with timeout
        println!("Waiting 5s for output...");
        std::thread::sleep(Duration::from_secs(5));

        // Force cleanup
        let _ = TerminateProcess(pi.hProcess, 1);
        let _ = CloseHandle(input_write);
        ClosePseudoConsole(hpc);

        match reader.join() {
            Ok((all_output, read_count)) => {
                println!("Read operations: {}", read_count);
                let text = String::from_utf8_lossy(&all_output);
                if text.contains("hello") {
                    println!("PASS: found 'hello' in output");
                } else {
                    println!("FAIL: 'hello' not found in output");
                }
                print_output(&all_output);
            }
            Err(_) => println!("Reader thread panicked"),
        }

        let _ = CloseHandle(output_read);
        let _ = WaitForSingleObject(pi.hProcess, 2000);
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
    }
}
