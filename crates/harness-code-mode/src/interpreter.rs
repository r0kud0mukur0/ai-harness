async fn run_javascript(
    source: String,
    state: Arc<Bridge>,
    handle: tokio::runtime::Handle,
    cancel: CancellationToken,
    stop: Arc<AtomicU8>,
    deadline: Instant,
) -> Result<String, Error> {
    let runtime =
        AsyncRuntime::new().map_err(|e| js_error(ErrorKind::Worker, e.to_string(), &stop))?;
    runtime.set_memory_limit(MAX_MEMORY_BYTES).await;
    runtime.set_max_stack_size(MAX_STACK_BYTES).await;
    runtime
        .set_host_promise_rejection_tracker(Some(Box::new(|_, _, _, _| {})))
        .await;
    let interrupt_cancel = cancel.clone();
    let interrupt_stop = stop.clone();
    runtime
        .set_interrupt_handler(Some(Box::new(move || {
            if Instant::now() >= deadline {
                let _ = interrupt_stop.compare_exchange(0, 2, Ordering::SeqCst, Ordering::SeqCst);
            } else if interrupt_cancel.is_cancelled() {
                let _ = interrupt_stop.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
            }
            if interrupt_stop.load(Ordering::SeqCst) != 0 {
                interrupt_cancel.cancel();
                true
            } else {
                false
            }
        })))
        .await;
    let context = AsyncContext::custom::<(
        intrinsic::Eval,
        intrinsic::Json,
        intrinsic::Promise,
        intrinsic::RegExpCompiler,
        intrinsic::RegExp,
    )>(&runtime)
    .await
    .map_err(|e| js_error(ErrorKind::Worker, e.to_string(), &stop))?;

    let execution = context.async_with(async |ctx| {
        install_bridge(&ctx, state, handle)?;
        let program = format!("(async function() {{\n{source}\n}})()");
        let promise = ctx
            .eval::<rquickjs::Promise, _>(program)
            .catch(&ctx)
            .map_err(|e| caught_error(&ctx, e, &stop))?;
        let value = promise
            .into_future::<Value>()
            .await
            .catch(&ctx)
            .map_err(|e| caught_error(&ctx, e, &stop))?;
        let output = ctx
            .json_stringify(value)
            .catch(&ctx)
            .map_err(|e| caught_error(&ctx, e, &stop))?
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::OutputLimit,
                    "Code Mode must return a JSON value, not undefined",
                )
            })?
            .to_cstring()
            .map_err(|e| js_error(ErrorKind::Script, e.to_string(), &stop))?;
        if output.len() > MAX_OUTPUT_BYTES {
            return Err(Error::new(
                ErrorKind::OutputLimit,
                format!("Code Mode output exceeds {MAX_OUTPUT_BYTES} bytes"),
            ));
        }
        Ok(output.as_str().to_owned())
    });
    let mut result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(js_error(ErrorKind::Cancelled, "Code Mode was cancelled".into(), &stop)),
        result = execution => result,
    };
    if result.as_ref().is_err_and(|e| e.message == "null") {
        // QuickJS can lose its exception object when promise allocation exhausts the heap.
        let usage = runtime.memory_usage().await;
        let remaining = usage.malloc_limit.saturating_sub(usage.malloc_size);
        if remaining <= MAX_ERROR_BYTES as i64 {
            result = Err(Error::new(
                ErrorKind::MemoryLimit,
                format!(
                    "JavaScript failed with only {remaining} bytes left in its {MAX_MEMORY_BYTES} byte heap"
                ),
            ));
        }
    }
    cancel.cancel();
    drop(context);
    drop(runtime);
    result
}

fn install_bridge<'js>(
    ctx: &Ctx<'js>,
    state: Arc<Bridge>,
    handle: tokio::runtime::Handle,
) -> Result<(), Error> {
    let call_state = state.clone();
    let call = Function::new(
        ctx.clone(),
        Async(
            move |ctx: Ctx<'js>, name: rquickjs::String<'js>, args: Opt<Value<'js>>| {
                let started = (|| {
                    let name = name.to_cstring()?;
                    if name.is_empty() || name.len() > 128 {
                        return Err(Exception::throw_type(
                            &ctx,
                            "tool name must be 1 to 128 bytes",
                        ));
                    }
                    let input = match args.0 {
                        None => None,
                        Some(value) => {
                            let text = ctx
                                .json_stringify(value)?
                                .ok_or_else(|| {
                                    Exception::throw_type(
                                        &ctx,
                                        "tool arguments must be a JSON object",
                                    )
                                })?
                                .to_cstring()?;
                            if text.len() > MAX_CALL_INPUT_BYTES {
                                return Err(Exception::throw_range(
                                    &ctx,
                                    "tool arguments exceed 65536 bytes",
                                ));
                            }
                            Some(text.as_str().to_owned())
                        }
                    };
                    call_state
                        .start(name.as_str().to_owned(), input, &handle)
                        .map_err(|e| Exception::throw_type(&ctx, &clip(&e, MAX_ERROR_BYTES)))
                })()
                .catch(&ctx);
                async move {
                    match started {
                        Err(e) => Err(e.throw(&ctx)),
                        Ok(rx) => match rx.await {
                            Err(_) => Err(Exception::throw_message(
                                &ctx,
                                "Code Mode tool call was cancelled",
                            )),
                            Ok(reply) => {
                                let text = String::from_utf8(reply.payload).map_err(|_| {
                                    Exception::throw_internal(
                                        &ctx,
                                        "tool returned invalid UTF-8 JSON",
                                    )
                                })?;
                                if reply.error {
                                    let message = serde_json::from_str::<String>(&text)
                                        .unwrap_or_else(|_| "tool call failed".into());
                                    Err(Exception::throw_message(
                                        &ctx,
                                        &clip(&message, MAX_ERROR_BYTES),
                                    ))
                                } else {
                                    ctx.json_parse(text).map_err(|_| {
                                        Exception::throw_internal(
                                            &ctx,
                                            "tool returned invalid JSON",
                                        )
                                    })
                                }
                            }
                        },
                    }
                }
            },
        ),
    )
    .map_err(|e| {
        js_error(
            ErrorKind::Worker,
            e.to_string(),
            &Arc::new(AtomicU8::new(0)),
        )
    })?;
    let definitions = state.definitions.clone();
    let list = Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
        ctx.json_parse(definitions.clone())
    })
    .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    let tools =
        Object::new(ctx.clone()).map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    tools
        .set("call", call.clone())
        .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    tools
        .set("list", list.clone())
        .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    let freeze = ctx
        .eval::<Function, _>("Object.freeze")
        .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    for value in [
        call.into_value(),
        list.into_value(),
        tools.clone().into_value(),
    ] {
        freeze
            .call::<_, ()>((value,))
            .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    }
    ctx.globals()
        .set("tools", tools)
        .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    ctx.eval::<(), _>(
        "Object.defineProperty(globalThis, 'tools', {writable: false, configurable: false})",
    )
    .map_err(|e| Error::new(ErrorKind::Worker, e.to_string()))?;
    Ok(())
}

fn caught_error<'js>(ctx: &Ctx<'js>, error: CaughtError<'js>, stop: &Arc<AtomicU8>) -> Error {
    let message = match error {
        CaughtError::Exception(e) => e
            .as_object()
            .get::<_, rquickjs::String>("message")
            .ok()
            .and_then(|s| s.to_cstring().ok())
            .map(|s| clip(s.as_str(), MAX_ERROR_BYTES))
            .unwrap_or_else(|| "JavaScript exception".into()),
        CaughtError::Value(v) => ctx
            .json_stringify(v)
            .ok()
            .flatten()
            .and_then(|s| s.to_cstring().ok())
            .map(|s| clip(s.as_str(), MAX_ERROR_BYTES))
            .unwrap_or_else(|| "JavaScript threw a non-JSON value".into()),
        CaughtError::Error(e) => e.to_string(),
    };
    js_error(ErrorKind::Script, message, stop)
}

fn js_error(kind: ErrorKind, message: String, stop: &Arc<AtomicU8>) -> Error {
    match stop.load(Ordering::SeqCst) {
        1 => Error::new(ErrorKind::Cancelled, "Code Mode was cancelled"),
        2 => Error::new(ErrorKind::Timeout, "Code Mode exceeded its deadline"),
        _ if message.to_ascii_lowercase().contains("out of memory")
            || message == "out of memory" =>
        {
            Error::new(
                ErrorKind::MemoryLimit,
                format!("JavaScript exceeded its {MAX_MEMORY_BYTES} byte memory limit"),
            )
        }
        _ if message.to_ascii_lowercase().contains("stack overflow")
            || message
                .to_ascii_lowercase()
                .contains("maximum call stack size exceeded") =>
        {
            Error::new(
                ErrorKind::StackLimit,
                format!("JavaScript exceeded its {MAX_STACK_BYTES} byte stack limit"),
            )
        }
        _ => Error::new(kind, message),
    }
}

fn clip(value: &str, max: usize) -> String {
    if value.len() <= max {
        return value.to_string();
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}
