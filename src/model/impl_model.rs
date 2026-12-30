// Part impl_model of `model.rs`, textually included via `include!` so every item keeps its
// module, paths and visibility. Edit here; do not declare this file as a module.

impl Model {
    pub(crate) fn configure_client(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        if self.no_proxy || (endpoint_authenticated(self.api, self.key.is_some()) && self.base.scheme() == "http") {
            builder.no_proxy()
        } else {
            crate::platform::with_system_proxy(builder)
        }
    }

    pub(crate) fn credential_kind(&self) -> Option<&'static str> {
        if self.key.is_some() { return Some("API key"); }
        if self.api != Api::Bedrock { return None; }
        if wire::bearer_token().is_some() { return Some("Bedrock bearer"); }
        sigv4::Credentials::from_env().ok().map(|_| "AWS SigV4")
    }

    pub(crate) fn diagnostic_name(&self) -> String { diagnostic_id(&self.name, self.key.as_deref()) }

    pub(crate) fn diagnostic_profile(&self) -> String {
        diagnostic_id(self.profile.as_deref().unwrap_or_default(), self.key.as_deref())
    }

    /// The protocol the next request speaks: Chat once a `/responses` endpoint
    /// answered 404/405. Only Responses has that fallback; a native protocol or an
    /// Azure route never changes codec behind the user's back.
    fn remember_api_fallback(&self) {
        if let Ok(mut at) = self.api_fallback.lock() {
            *at = Some(Instant::now());
        }
    }

    pub(crate) fn effective_api(&self) -> Api {
        if self.api == Api::Responses
            && let Ok(mut at) = self.api_fallback.lock()
        {
            match *at {
                Some(when) if when.elapsed() < API_FALLBACK_TTL => return Api::Chat,
                Some(_) => *at = None,
                None => {}
            }
        }
        self.api
    }

    /// Whether switching reasoning effort on this model preserves the provider's
    /// server-side prompt cache (Responses / Azure Responses send a stable
    /// `prompt_cache_key` and adjust reasoning effort without rewriting the prefix).
    pub(crate) fn supports_cache_safe_effort(&self) -> bool {
        matches!(self.effective_api(), Api::Responses | Api::AzureResponses)
    }

    pub(crate) fn capabilities(&self) -> ModelCapabilities {
        let mut caps = detect_capabilities(self.api, &self.name);
        if let Some(n) = self.options.num_ctx { caps.context_window = u64::from(n); }
        caps
    }

    pub(crate) fn context_window(&self) -> u64 { self.capabilities().context_window }

    pub(crate) fn origin(&self) -> String { self.url.origin().ascii_serialization() }

    /// Cache/capability identity: normalized scheme/host/port with case-sensitive tenant path.
    pub(crate) fn endpoint_scope(&self) -> String { wire::normalized_root(&self.base) }

    /// Provider admission scope: normalized root plus resolved account identity and auth
    /// route, hashed. Model id is excluded so one account shares limits across models.
    pub(crate) fn account_scope(&self) -> String {
        wire::list_scope(self.api, &self.base, &self.options, self.key.as_deref())
    }

    /// The version the route asks for (Azure), as configured or defaulted.
    pub(crate) fn api_version(&self) -> Option<String> { self.options.api_version.clone() }

    /// The region the route is bound to (Bedrock).
    pub(crate) fn region(&self) -> Option<String> { self.options.region.clone() }

    pub(crate) fn options(&self) -> &Options { &self.options }

    pub(crate) fn apply_effort(&mut self, setting: Option<crate::Effort>) {
        if let Some(effort) = setting {
            self.effort = effort;
            self.explicit_off = effort == crate::Effort::None;
        }
    }

    /// The protocol the given base and model speak when nothing pins one.
    pub(crate) fn auto_api(&self) -> Api {
        reqwest::Url::parse(&self.given).map(|url| Api::detect(&url, &self.name)).unwrap_or(Api::Chat)
    }

    /// How the route authenticates, as the runtime reports it.
    pub(crate) fn auth_mode(&self) -> &'static str {
        self.route(self.api).map(|route| route.auth.label()).unwrap_or("auto")
    }

    pub(crate) fn override_base(&self, base: &str) -> Result<Self> {
        if self.key.is_some() && wire::root(self.api, base)?.origin() != self.url.origin() {
            return Err("cannot send a profile credential to a different origin; configure a separate profile".into());
        }
        let mut replacement =
            Self::configure_with(base, self.key.clone(), &self.name, false, self.api, self.options.clone())?;
        replacement.effort = self.effort;
        replacement.explicit_off = self.explicit_off;
        replacement.profile = self.profile.clone();
        Ok(replacement)
    }

    pub(crate) fn vision_id(&self) -> String {
        let account = self.account_scope();
        probe_id(self.profile.as_deref().unwrap_or(""), &self.name, self.url.as_str(), self.api, &account)
    }

    /// Moves the model to another protocol over the same root and credential. Fields
    /// the protocol does not use are dropped; a route that cannot be built is an error
    /// and leaves the model unchanged.
    pub(crate) fn set_api(&mut self, api: Api) -> Result<()> {
        if self.api == api { return Ok(()); }
        let replacement = self.reconfigure(api, self.options.clone())?;
        *self = replacement;
        Ok(())
    }

    /// The same model, profile and credential speaking `api` with `options`: what a
    /// protocol switch or a re-resolved profile is built from.
    pub(crate) fn reconfigure(&self, api: Api, options: Options) -> Result<Self> {
        let mut model = Self::configure_with(self.base.as_str(), self.key.clone(), &self.name, self.no_proxy, api, options)?;
        model.profile = self.profile.clone();
        model.project = self.project.clone();
        model.cache_key = self.cache_key.clone();
        model.effort = self.effort;
        model.explicit_off = self.explicit_off;
        model.progress = self.progress;
        model.plan = self.plan;
        model.given = self.given.clone();
        Ok(model)
    }

    pub fn new(base: &str, key: Option<String>, name: &str) -> Result<Self> {
        Self::configure(base, key, name, false, Api::Chat)
    }

    #[cfg(test)]
    pub fn without_proxy(base: &str, key: Option<String>, name: &str) -> Result<Self> {
        Self::configure(base, key, name, true, Api::Chat)
    }

    pub(crate) fn configure(base: &str, key: Option<String>, name: &str, no_proxy: bool, api: Api) -> Result<Self> {
        Self::configure_with(base, key, name, no_proxy, api, Options::default())
    }

    /// Builds a model for `api` over `base`: the root normalized for that protocol,
    /// the inference route checked and built once, the options kept to what the
    /// protocol sends.
    pub(crate) fn configure_with(
        base: &str,
        key: Option<String>,
        name: &str,
        no_proxy: bool,
        api: Api,
        options: Options,
    ) -> Result<Self> {
        if name.trim().is_empty() { return Err("invalid model configuration".into()); }
        let options = options.retain(api)?;
        let root = wire::root(api, base)?;
        // Bedrock always carries a credential: a bound key, the ambient bearer
        // token or a SigV4 signature.
        require_tls(&root, endpoint_authenticated(api, key.is_some()))?;
        wire::check_access(api, &root, &options, key.as_deref())?;
        let url = wire::route(api, &root, name, &options, key.as_deref())?.url;
        let idle_read_timeout = parse_idle_timeout(std::env::var("LYON_MODEL_IDLE_SECS").ok().as_deref());
        let client = build_streaming_client(
            &url,
            endpoint_authenticated(api, key.is_some()),
            no_proxy,
            idle_read_timeout,
        )?;
        Ok(Self {
            api,
            admission: None,
            provider: None,
            budget: None,
            api_fallback: std::sync::Arc::new(std::sync::Mutex::new(None)),
            profile: None,
            project: String::new(),
            cache_key: None,
            client,
            idle_read_timeout,
            base: root,
            given: crate::model::normalize_base(base),
            url,
            options,
            no_proxy,
            key,
            name: name.to_owned(),
            effort: crate::Effort::None,
            explicit_off: false,
            progress: None,
            plan: false,
        })
    }

    /// The route of the next request for `api`: the checked URL, framing and auth.
    fn route(&self, api: Api) -> Result<wire::Route> {
        wire::route(api, &self.base, &self.name, &self.options, self.key.as_deref())
    }

    /// The identity a native replay of the next request is bound to.
    fn native_source(&self, route: &wire::Route) -> String {
        wire::native_source(
            self.api,
            &self.base,
            &self.name,
            route,
            self.profile.as_deref().unwrap_or(""),
            self.key.as_deref(),
        )
    }

    pub async fn list_models(base: &str, key: Option<&str>, no_proxy: bool) -> Result<Vec<String>> {
        Self::discover_models(base, key, no_proxy).await.map(|(models, _)| models)
    }

    /// The models of the endpoint and the base they belong to. A base without a path
    /// (`https://host`) whose `/models` answers 404 is asked again at `/v1/models`, and
    /// `<base>/v1` is then the base returned; every other base is returned as given. When
    /// the second request fails as well, the error is the first answer's.
    pub async fn discover_models(base: &str, key: Option<&str>, no_proxy: bool) -> Result<(Vec<String>, String)> {
        Self::discover_with(Api::Chat, base, key, no_proxy, &Options::default()).await
    }

    /// `discover_models` for one protocol: the OpenAI codecs keep their bare-host
    /// `/v1` retry; a native protocol pages its own listing with its own headers, and
    /// a protocol without a listing says so instead of guessing.
    pub(crate) async fn discover_with(
        api: Api,
        base: &str,
        key: Option<&str>,
        no_proxy: bool,
        options: &Options,
    ) -> Result<(Vec<String>, String)> {
        // A protocol without a listing says so before anything is checked or sent:
        // Azure and Bedrock models are entered by hand.
        if !api.listable() { return Err(wire::UNSUPPORTED_LIST.into()); }
        if !api.legacy_codec() {
            return Self::discover_native(api, base, key, no_proxy, options).await;
        }
        let _ = options;
        let base = normalize_base(base);
        let url = endpoint(&base)?;
        require_tls(&url, endpoint_authenticated(api, key.is_some()))?;
        let client = build_client(&url, endpoint_authenticated(api, key.is_some()), no_proxy, LIST_TIMEOUT)?;
        let first = match Self::get_models(&client, models_url(&url), key).await {
            Ok(models) => return Ok((models, base)),
            Err(first) => first,
        };
        let bare = url.path() == "/" && matches!(first.downcast_ref::<Status>(), Some(Status(404)));
        if !bare { return Err(first); }
        let mut v1 = url.clone();
        v1.set_path("/v1");
        Self::get_models(&client, models_url(&v1), key).await.map(|models| (models, format!("{base}/v1"))).or(Err(first))
    }

    /// Walks a native listing page by page: the protocol's headers on every request,
    /// the body bounded per page and in total, at most [`wire::LIST_PAGE_LIMIT`] pages
    /// and 512 ids, the page token placed by the builder and never from the user.
    async fn discover_native(
        api: Api,
        base: &str,
        key: Option<&str>,
        no_proxy: bool,
        options: &Options,
    ) -> Result<(Vec<String>, String)> {
        let options = options.clone().retain(api)?;
        let root = wire::root(api, base)?;
        require_tls(&root, endpoint_authenticated(api, key.is_some()))?;
        if api.requires_key() && key.is_none() { return Err(MISSING_CREDENTIAL.into()); }
        let mut url = wire::models_route(api, &root).ok_or_else(|| wire::UNSUPPORTED_LIST.to_owned())?;
        let route = wire::route(api, &root, "models", &options, key)?;
        let client = build_client(&url, endpoint_authenticated(api, key.is_some()), no_proxy, LIST_TIMEOUT)?;
        let mut ids: Vec<String> = Vec::new();
        let mut total = 0usize;
        for _ in 0..wire::LIST_PAGE_LIMIT {
            let body = Self::get_page(&client, url.clone(), &route, key, &mut total).await?;
            let (page, next) = match api {
                Api::Anthropic => anthropic::list_ids(&body)?,
                Api::Gemini => gemini::list_ids(&body)?,
                Api::Ollama => ollama::list_ids(&body)?,
                _ => return Err(wire::UNSUPPORTED_LIST.into()),
            };
            for id in page {
                if ids.len() >= 512 { break; }
                if key.is_none_or(|secret| !id.contains(secret)) && !ids.contains(&id) { ids.push(id); }
            }
            match (api, next) {
                (Api::Anthropic, Some(last)) => {
                    url.query_pairs_mut().clear().append_pair("after_id", &last);
                }
                (Api::Gemini, Some(token)) => {
                    url.query_pairs_mut().clear().append_pair("pageToken", &token);
                }
                (_, _) => break,
            }
            if ids.len() >= 512 { break; }
        }
        ids.sort();
        Ok((ids, wire::normalized_root(&root)))
    }

    /// `GET url` of a native listing page: the route's headers, the body bounded,
    /// an answer that is not 2xx is [`Status`].
    async fn get_page(
        client: &Client,
        url: Url,
        route: &wire::Route,
        key: Option<&str>,
        total: &mut usize,
    ) -> Result<Vec<u8>> {
        // A listing is a JSON document whatever the inference route streams.
        let mut headers = route.headers(key)?;
        headers.insert(reqwest::header::ACCEPT, reqwest::header::HeaderValue::from_static(wire::JSON));
        let response = client.get(url).headers(headers).send().await.map_err(|error| {
            if error.is_timeout() {
                format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
            } else {
                "model list request failed".to_owned()
            }
        })?;
        if !response.status().is_success() { return Err(Status(response.status().as_u16()).into()); }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                if error.is_timeout() {
                    format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
                } else {
                    "model list interrupted".to_owned()
                }
            })?;
            if total.saturating_add(chunk.len()) > LIST_LIMIT {
                return Err("model list too large".into());
            }
            *total += chunk.len();
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    /// `GET url` for the ids a models endpoint lists: the bearer token when `key` is
    /// given, the body bounded by `LIST_LIMIT` and every id cleared of the key; an answer
    /// that is not 2xx is [`Status`].
    async fn get_models(client: &Client, url: Url, key: Option<&str>) -> Result<Vec<String>> {
        let mut request = client.get(url);
        if let Some(key) = key { request = request.bearer_auth(key); }
        let response = request.send().await.map_err(|error| {
            if error.is_timeout() {
                format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
            } else {
                "model list request failed".to_owned()
            }
        })?;
        if !response.status().is_success() { return Err(Status(response.status().as_u16()).into()); }
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                if error.is_timeout() {
                    format!("model list timeout ({}s)", LIST_TIMEOUT.as_secs())
                } else {
                    "model list interrupted".to_owned()
                }
            })?;
            if chunk.len() > LIST_LIMIT.saturating_sub(body.len()) {
                return Err("model list too large".into());
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| "invalid model list response")?;
        if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
            let msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| err_val.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            return match msg {
                Some(m) => {
                    let safe = sanitize_stream_error(m, key);
                    Err(format!("model returned an error: {safe}").into())
                }
                None => Err("model returned an error".into()),
            };
        }
        let data = value["data"].as_array().ok_or("invalid model list response")?;
        let mut ids: Vec<String> = data
            .iter()
            .filter_map(|item| item["id"].as_str())
            .filter(|id| safe_id(id) && key.is_none_or(|secret| !id.contains(secret)))
            .map(str::to_owned)
            .collect();
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    pub async fn complete(&self, messages: &[Value], tools: &[Value], tx: &Sender<Event>) -> Result<Value> {
        self.complete_with_usage(messages, tools, tx).await.map(|(message, _)| message)
    }

    /// `complete`, also reporting the token usage the provider returned (zero when none).
    pub async fn complete_with_usage(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
    ) -> Result<(Value, Usage)> { self.complete_with_hint(messages, tools, tx, None).await }

    /// Shared transport for normal turns and the isolated image probe.
    pub(crate) async fn complete_with_hint(
        &self,
        messages: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
        hint: Option<String>,
    ) -> Result<(Value, Usage)> { self.complete_with_transcript(messages, &[], tools, tx, hint).await }

    /// [`Self::complete_with_hint`] for a turn whose request `messages` is a compacted
    /// window of `transcript`. The window alone is sent; the transcript, borrowed for
    /// this request only, just tells the native id allocator which call ids the stored
    /// history still holds, so an upstream id reused after its exchange was summarized
    /// resolves to a synthetic id instead of a duplicate (see [`history::Ids::reserving`]).
    pub(crate) async fn complete_with_transcript(
        &self,
        messages: &[Value],
        transcript: &[Value],
        tools: &[Value],
        tx: &Sender<Event>,
        hint: Option<String>,
    ) -> Result<(Value, Usage)> {
        let mut slots = Vec::with_capacity(2);
        let result = self.stream_attempts(messages, transcript, tools, tx, hint, &mut slots).await;
        if result.is_ok() {
            if let Some(gate) = &self.admission { gate.success(); }
            if let Some(gate) = &self.provider { gate.success(); }
        }
        result
    }

    async fn stream_attempts(&self, messages: &[Value], transcript: &[Value], tools: &[Value], tx: &Sender<Event>, hint: Option<String>, slots: &mut Vec<crate::scheduler::Slot>) -> Result<(Value, Usage)> {
        let legacy = self.api.legacy_codec();
        // Rebuild only on codec or effort changes. Ordinary retries reuse the wire body.
        let make_base = || {
            let mut base_body = json!({"model": self.name, "messages": messages, "stream": true});
            let history = base_body["messages"].as_array_mut().unwrap();
            // The private replay envelope is read by a native projection, which replays it
            // only for the source it was signed for; an OpenAI-compatible server never
            // sees it, nor does a native protocol after a switch away from its codec.
            for msg in history.iter_mut() {
                if let Some(obj) = msg.as_object_mut() {
                    obj.remove("lyon_failed");
                    obj.remove("lyon_user_turn");
                    obj.remove("lyon_elapsed_ms");
                    obj.remove("lyon_interruption");
                    obj.remove("lyon_thinking");
                    obj.remove("lyon_thinking_ms");
                    obj.remove("lyon_steering");
                    if legacy { obj.remove("lyon_native"); }
                }
            }
            if let Some(content) = &hint { history.push(json!({"role":"user", "content":content})); }
            if !self.project.is_empty() {
                history.insert(0, json!({"role":"system", "content":self.project}));
            }
            if self.plan {
                history.insert(0,json!({"role":"system", "content":"Plan first. Inspect only with read-only tools. Propose steps, risks and verification. Do not modify files or execute commands."}));
            }
            base_body
        };
        let base_body = make_base();
        let key = self.key.as_deref();
        if self.api.requires_key() && key.is_none() { return Err(MISSING_CREDENTIAL.into()); }
        // Every secret the attempts carry: the key, plus the Bearer token or the
        // SigV4 credentials of each attempt as they are resolved.
        let mut secrets = wire::Secrets::new(key);
        // The route of the configured protocol: its URL is the first attempt's, and it
        // stays the reference for headers, framing and the replay source.
        let route = self.route(self.api)?;
        let source = self.native_source(&route);
        // Protocol and URL of the first attempt. A `/responses` endpoint that already
        // answered 404/405 is not asked again: the Chat URL goes first.
        let (mut api, mut url) = if legacy
            && self.api == Api::Responses
            && self.effective_api() == Api::Chat
            && let Some(prefix) = route.url.path().strip_suffix("/responses")
        {
            let mut chat_url = route.url.clone();
            chat_url.set_path(&format!("{prefix}/chat/completions"));
            (Api::Chat, chat_url)
        } else {
            (self.api, route.url.clone())
        };
        // A background refresh can discover /v1 after this live client was built.
        if legacy
            && self.profile.is_some()
            && matches!(url.path(), "/responses" | "/chat/completions")
            && crate::profiles::discovered_v1(&url.origin().ascii_serialization(), key)
        {
            url.set_path(&format!("/v1{}", url.path()));
        }
        let origin = self.endpoint_scope();
        let build_body = |api: Api, mut body: Value, effort: crate::Effort| -> Result<Value> {
            let spec = capabilities::detect_effort_spec(api, &self.name, Some(&origin), &self.account_scope());
            let wire_effort = spec.openai_wire(effort);
            match api {
                Api::Chat | Api::Azure => {
                    if let Some(level) = wire_effort {
                        body["reasoning_effort"] = json!(level);
                    }
                    if !tools.is_empty() { body["tools"] = json!(tools); }
                    Ok(azure::body(api, body))
                }
                Api::Responses | Api::AzureResponses => {
                    responses::convert_with_wire(&mut body, tools, wire_effort, self.cache_key.as_deref())?;
                    Ok(azure::body(api, body))
                }
                _ => unreachable!("native protocols build their body from the canonical history"),
            }
        };
        // A native protocol projects the augmented history once; the projection is
        // rebuilt from that same history for every attempt and after any switch.
        let native_body = |api: Api, body: Value, effort: crate::Effort| -> Result<Value> {
            let groups = history::canonical(body["messages"].as_array().ok_or("invalid model input")?)?;
            let probe_tokens = body.get("max_tokens").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
            match api {
                Api::Anthropic => anthropic::encode(&self.name, &groups, tools, effort, &self.options, &source),
                Api::Gemini => gemini::encode(&self.name, &groups, tools, effort, &self.options, &source),
                Api::Ollama => ollama::encode(&self.name, &groups, tools,
                    (effort != crate::Effort::None || self.explicit_off).then_some(effort), &self.options, probe_tokens),
                Api::Bedrock => bedrock::encode(&self.name, &groups, tools, effort, &self.options, &source),
                _ => unreachable!("native body on an OpenAI codec"),
            }
        };
        // The request seeds the allocator with what the model sees; the transcript adds
        // the ids of completed exchanges a mid-turn compaction summarized away.
        let ids = history::Ids::new(api, base_body["messages"].as_array().unwrap()).reserving(transcript);
        let mut active_effort = self.effort;
        let mut body = if legacy { build_body(api, base_body, active_effort)? } else { native_body(api, base_body, active_effort)? };
        let retry_limit = parse_max_retries(std::env::var("LYON_MAX_RETRIES").ok().as_deref());
        let mut requested;
        let mut attempt = 0;
        let mut fell_back = false;
        let mut effort_adapted = false;
        let mut learned_effort: Option<capabilities::EffortSpec> = None;
        let mut request_usage = true;
        loop {
            if matches!(api, Api::Chat | Api::Azure) && request_usage {
                body["stream_options"] = json!({"include_usage": true});
            }
            if let Some(gate) = &self.provider { slots.push(gate.acquire_paced().await); }
            if let Some(gate) = &self.admission { slots.push(gate.acquire().await); }
            let bytes = serde_json::to_vec(&body)?;
            let estimate = bytes.len() as u64 / 3 + OUTPUT_RESERVE;
            requested = std::time::Instant::now();
            // A key that is not a header value never leaves: the request fails as
            // unsent, the way the legacy codecs always did. A credential fault of
            // its own (a missing AWS pair, a region) is reported as what it is.
            let headers = wire::attempt_headers(&route, &url, &bytes, key, &mut secrets).map_err(|error| {
                if error.is::<wire::InvalidHeader>() { REQUEST_FAILED.to_owned() } else { error.to_string() }
            })?;
            let request = self.client.post(url.clone()).headers(headers).body(bytes);
            // The reservation lives until this attempt is answered: a failure gives the
            // estimate back, a reply replaces it with the usage the provider reported.
            let reservation = match self.budget.as_ref() {
                Some(budget) => Some(budget.admit(estimate).await?),
                None => None,
            };
            let deadline = reservation
                .as_ref()
                .and_then(crate::scheduler::Reservation::deadline)
                .map(tokio::time::Instant::from_std);
            let sent = match deadline {
                Some(at) => match tokio::time::timeout_at(at, request.send()).await {
                    Ok(sent) => sent,
                    Err(_) => {
                        if let Some(budget) = &self.budget {
                            budget.mark_deadline();
                        }
                        return Err("deadline".into());
                    }
                },
                None => request.send().await,
            };
            let response = match sent {
                Ok(response) => response,
                Err(error) => {
                    let connect = error.is_connect();
                    let retryable = error.is_timeout() || connect || error.is_request();
                    let text = send_error(error, self.idle_read_timeout);
                    if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                        let wait = RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)];
                        gate.throttled_for(if retryable { wait } else { Duration::from_secs(5) });
                    }
                    if let Some(reservation) = reservation {
                        if connect { reservation.unsent()?; } else { reservation.release()?; }
                    }
                    if retryable && attempt < retry_limit {
                        slots.clear();
                        tx.send(Event::Retry { attempt: attempt + 1, max: retry_limit, reason: text })
                            .await
                            .map_err(|_| "model output receiver closed")?;
                        tokio::time::sleep(retry_jitter(RETRY_BACKOFF[attempt])).await;
                        attempt += 1;
                        continue;
                    }
                    return Err(text.into());
                }
            };
            let status = response.status();
            if status.is_success() {
                // The body is read here, inside the retry loop: a 200 whose stream fails or
                // ends before the model produced anything is worth another attempt, exactly
                // like a request that never got its headers.
                let result = if legacy {
                    let read = self.read_response(response, api.codec(), key, requested, tx, !tools.is_empty());
                    match deadline {
                        Some(at) => match tokio::time::timeout_at(at, read).await {
                            Ok(result) => result,
                            Err(_) => {
                                if let Some(budget) = &self.budget { budget.mark_deadline(); }
                                return Err("deadline".into());
                            }
                        },
                        None => read.await,
                    }
                } else {
                    let read = async {
                        let reply =
                            wire::read_native(response, &route, &secrets, ids.clone(), self.progress, requested, tx).await?;
                        if api == Api::Gemini
                            && let Err(error) = gemini::validate_calls(&body, &reply.parts)
                        {
                            return Err(StreamFailure {
                                text: error.to_string(),
                                usage: reply.usage,
                                remote: true,
                            }
                            .into());
                        }
                        let mut message = reply.message;
                        if !reply.parts.is_empty() {
                            let envelope = match wire::envelope(api, &source, &reply.parts) {
                                Ok(envelope) => envelope,
                                Err(error) => {
                                    return Err(StreamFailure {
                                        text: error.to_string(),
                                        usage: reply.usage,
                                        remote: true,
                                    }
                                    .into());
                                }
                            };
                            message["lyon_native"] = envelope;
                        }
                        Ok((message, reply.usage))
                    };
                    match deadline {
                        Some(at) => match tokio::time::timeout_at(at, read).await {
                            Ok(result) => result,
                            Err(_) => {
                                if let Some(budget) = &self.budget { budget.mark_deadline(); }
                                return Err("deadline".into());
                            }
                        },
                        None => read.await,
                    }
                };
                let first = result.as_ref().err().and_then(|error| error.downcast_ref::<FirstDelta>()).cloned();
                let Some(first) = first else {
                    let (message, usage) = match result {
                        Ok((message, usage)) => (message, usage),
                        Err(error) => {
                            let (usage, remote) = match error.downcast_ref::<StreamFailure>() {
                                Some(failure) => (Some(failure.usage), failure.remote),
                                None if error.downcast_ref::<FinalFailure>().is_some()
                                    || error.to_string() == "model output receiver closed" => (None, false),
                                None => (None, true),
                            };
                            if remote {
                                if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                                    gate.throttled_for(Duration::from_secs(2));
                                }
                                slots.clear();
                            }
                            if let Some(reservation) = reservation {
                                if let Some(usage) = usage {
                                    reservation.settle(usage.total())?;
                                } else {
                                    reservation.release()?;
                                }
                            }
                            return Err(if remote && error.downcast_ref::<StreamFailure>().is_none() {
                                StreamFailure { text: error.to_string(), usage: usage.unwrap_or_default(), remote: true }.into()
                            } else {
                                error
                            });
                        }
                    };
                    if let Some(reservation) = reservation { reservation.settle_usage(usage.prompt, usage.completion, usage.total())?; }
                    if fell_back { self.remember_api_fallback(); }
                    if let Some(spec) = learned_effort.take() {
                        capabilities::record_learned_effort(api, &origin, &self.name, &self.account_scope(), spec);
                    }
                    return Ok((message, usage));
                };
                let text = if first.timeout {
                    format!("{STREAM_TIMEOUT} ({}s; try increasing LYON_MODEL_IDLE_SECS)", self.idle_read_timeout.as_secs())
                } else {
                    first.text.to_owned()
                };
                if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                    gate.throttled_for(if first.timeout { Duration::from_secs(5) } else { RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)] });
                }
                slots.clear();
                if let Some(reservation) = reservation {
                    if first.usage.is_zero() {
                        reservation.release()?;
                    } else {
                        reservation.settle(first.usage.total())?;
                    }
                }
                if attempt < retry_limit {
                    tx.send(Event::Retry { attempt: attempt + 1, max: retry_limit, reason: text })
                        .await
                        .map_err(|_| "model output receiver closed")?;
                    tokio::time::sleep(retry_jitter(RETRY_BACKOFF[attempt])).await;
                    attempt += 1;
                    continue;
                }
                return Err(text.into());
            }
            let retry_after = response.headers().get(reqwest::header::RETRY_AFTER).cloned();
            let error_type =
                response.headers().get("x-amzn-errortype").and_then(|value| value.to_str().ok()).map(str::to_owned);
            let raw_err = tokio::time::timeout(self.idle_read_timeout, error_body(response)).await.unwrap_or_default();
            let error = HttpError::parse(status.as_u16(), error_type.as_deref(), &raw_err);
            // Every remote failure class feeds the account gate, retryable or refused.
            if let Some(gate) = self.provider.as_ref().or(self.admission.as_ref()) {
                let retry_after = retry_after.as_ref().and_then(|value| value.to_str().ok());
                let default = if error.transient() { RETRY_BACKOFF[attempt.min(RETRY_BACKOFF.len() - 1)] } else { Duration::from_secs(2) };
                let wait = retry_delay(retry_after, SystemTime::now(), default);
                gate.throttled_for(if error.quota_restricted() || matches!(status.as_u16(), 401 | 403) {
                    wait.max(Duration::from_secs(30))
                } else {
                    wait
                });
            }
            if let Some(reservation) = reservation { reservation.release()?; }
            if api == Api::Responses
                && matches!(status.as_u16(), 404 | 405)
                && error.retryable != Some(false)
                && let Some(prefix) = url.path().strip_suffix("/responses")
            {
                slots.clear();
                fell_back = true;
                let chat_path = format!("{prefix}/chat/completions");
                url.set_path(&chat_path);
                api = Api::Chat;
                active_effort = self.effort;
                effort_adapted = false;
                body = build_body(Api::Chat, make_base(), active_effort)?;
                continue;
            }
            // Some compatible gateways reject this optional Chat field. Retry only
            // an explicit field rejection, once, before any output was delivered.
            if matches!(api, Api::Chat | Api::Azure) && request_usage && status.as_u16() == 400
                && error.retryable != Some(false)
            {
                let reason = error.message.as_deref().unwrap_or_default().to_ascii_lowercase();
                if (reason.contains("stream_options") || reason.contains("include_usage"))
                    && ["unsupported", "not supported", "unknown parameter", "unrecognized"].iter().any(|s| reason.contains(s))
                {
                    request_usage = false;
                    body.as_object_mut().expect("chat body").remove("stream_options");
                    slots.clear();
                    continue;
                }
            }
            // Layer 3 adaptive reasoning effort: if upstream rejects the effort value with
            // HTTP 400, learn the real supported enum (or downgrade xhigh/max -> high -> none)
            // and seamlessly retry once without failing the user's turn.
            let sent_effort = !legacy || body.get("reasoning_effort").is_some() || body.pointer("/reasoning/effort").is_some();
            if status.as_u16() == 400 && sent_effort && !effort_adapted && active_effort != crate::Effort::None {
                let plain = String::from_utf8_lossy(&raw_err);
                let message = error.message.as_deref().unwrap_or_else(|| {
                    if plain.trim_start().starts_with(['{', '[']) { "" } else { &plain }
                });
                let learned = capabilities::learn_effort_from_400(api, &origin, &self.name, message);
                let next_effort = if let Some(spec) = &learned {
                    Some(spec.clamp(active_effort))
                } else {
                    let lower = message.to_ascii_lowercase();
                    if (lower.contains("reasoning_effort") || lower.contains("reasoning.effort") || lower.contains("thinking"))
                        && matches!(active_effort, crate::Effort::XHigh | crate::Effort::Max)
                    {
                        Some(crate::Effort::High)
                    } else if lower.contains("reasoning_effort") || lower.contains("reasoning.effort") {
                        Some(crate::Effort::None)
                    } else {
                        None
                    }
                };
                if error.retryable == Some(false) { /* typed refusal: no adaptation bypass */ }
                else if let Some(downgraded) = next_effort.filter(|&e| e != active_effort) {
                    learned_effort = learned;
                    slots.clear();
                    effort_adapted = true;
                    active_effort = downgraded;
                    body = if legacy {
                        build_body(api, make_base(), active_effort)?
                    } else {
                        native_body(api, make_base(), active_effort)?
                    };
                    continue;
                }
            }
            // Publish backpressure before a released slot can wake another sender.
            slots.clear();
            let text = error.text(key, &secrets);
            let fallback_ok = error.retryable != Some(false);
            if error.transient() && attempt < retry_limit {
                tx.send(Event::Retry { attempt: attempt + 1, max: retry_limit, reason: text.clone() })
                    .await
                    .map_err(|_| "model output receiver closed")?;
                let wait = retry_delay(
                    retry_after.as_ref().and_then(|v| v.to_str().ok()),
                    SystemTime::now(),
                    RETRY_BACKOFF[attempt],
                );
                tokio::time::sleep(retry_jitter(wait)).await;
                attempt += 1;
                continue;
            }
            return Err(FinalFailure { text, retryable: fallback_ok }.into());
        }
    }

    /// Reads a successful response to the end. A body that fails or ends before the
    /// model produced anything is a [`FirstDelta`] error the caller may try again; every
    /// other failure is final.
    async fn read_response(
        &self,
        response: Response,
        api: Api,
        key: Option<&str>,
        requested: std::time::Instant,
        tx: &Sender<Event>,
        tools_advertised: bool,
    ) -> Result<(Value, Usage)> {
        let mut observed = Usage::default();
        let mut result = self
            .read_response_inner(response, api, key, requested, tx, tools_advertised, &mut observed)
            .await;
        if let Err(error) = &mut result
            && let Some(first) = error.downcast_mut::<FirstDelta>()
        {
            first.usage = observed;
        }
        match result {
            Err(error)
                if error.downcast_ref::<FirstDelta>().is_none()
                    && error.downcast_ref::<FinalFailure>().is_none()
                    && error.downcast_ref::<StreamFailure>().is_none()
                    && error.to_string() != "model output receiver closed" =>
            {
                Err(StreamFailure { text: error.to_string(), usage: observed, remote: true }.into())
            }
            result => result,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_response_inner(
        &self,
        response: Response,
        api: Api,
        key: Option<&str>,
        requested: std::time::Instant,
        tx: &Sender<Event>,
        tools_advertised: bool,
        observed: &mut Usage,
    ) -> Result<(Value, Usage)> {
        let is_json = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json")
            });
        let mut stream = response.bytes_stream();
        let mut buffer = Vec::new();
        let mut pending_cr = false;
        let mut total = 0usize;
        let mut decoder = Decoder {
            api,
            tools_advertised,
            credential: key,
            thought: self.progress.map(|visible| Thought::new(visible, requested)),
            ..Decoder::default()
        };
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => {
                    *observed = decoder.usage.unwrap_or_default();
                    if decoder.attempt_committed() { return Err("model response interrupted".into()); }
                    // Never formatted: the transport error can include the request URL.
                    let timeout = error.is_timeout();
                    return Err(FirstDelta {
                        text: if timeout { STREAM_TIMEOUT.to_owned() } else { "model response interrupted".to_owned() },
                        timeout,
                        usage: decoder.usage.unwrap_or_default(),
                    }
                    .into());
                }
            };
            total = total.checked_add(chunk.len()).ok_or("model response too large")?;
            if total > LIMIT { return Err("model response too large".into()); }
            if is_json {
                buffer.extend_from_slice(&chunk);
                continue;
            }
            let mut rest = chunk.as_ref();
            if pending_cr {
                pending_cr = false;
                if let Some(after_lf) = rest.strip_prefix(b"\n") { rest = after_lf; }
            }
            while !rest.is_empty() {
                match rest.iter().position(|&byte| byte == b'\n' || byte == b'\r') {
                    Some(pos) => {
                        let sep = rest[pos];
                        let piece = &rest[..pos];
                        if buffer.is_empty() {
                            let parsed = decoder.line(piece, tx).await;
                            *observed = decoder.usage.unwrap_or_default();
                            parsed?;
                        } else {
                            buffer.extend_from_slice(piece);
                            let parsed = decoder.line(&buffer, tx).await;
                            *observed = decoder.usage.unwrap_or_default();
                            parsed?;
                            buffer.clear();
                        }
                        rest = &rest[pos + 1..];
                        if sep == b'\r' {
                            if let Some(after_lf) = rest.strip_prefix(b"\n") {
                                rest = after_lf;
                            } else if rest.is_empty() { pending_cr = true; }
                        }
                    }
                    None => {
                        buffer.extend_from_slice(rest);
                        break;
                    }
                }
            }
            if decoder.done {
                if decoder.truncated() && !decoder.attempt_committed() {
                    return Err(truncated_before_output(decoder.usage.unwrap_or_default()).into());
                }
                let usage = decoder.usage.unwrap_or_default();
                return decoder.finish().map(|message| (message, usage));
            }
        }
        if is_json {
            if buffer.is_empty() {
                // A 200 that closed without a body: nothing arrived to accept or reject.
                return Err(truncated_before_output(Usage::default()).into());
            }
            let value: Value = serde_json::from_slice(&buffer).map_err(|_| "invalid model JSON response")?;
            if api == Api::Responses {
                decoder.cut = value["status"] == "incomplete"
                    && value["incomplete_details"]["reason"] == "max_output_tokens";
                let completed = decoder.completed(&value, tx).await;
                *observed = decoder.usage.unwrap_or_default();
                completed?;
                let usage = decoder.usage.unwrap_or_default();
                let cut = decoder.cut;
                return decoder.finish().map(|mut message| {
                    if cut { truncate_reply(&mut message); }
                    (message, usage)
                });
            }
            let usage = Usage::from_value(&value["usage"]).unwrap_or_default();
            *observed = usage;
            if value.get("error").is_some_and(|v| !v.is_null()) {
                return Err("model returned an error".into());
            }
            let choice =
                value.get("choices").and_then(Value::as_array).and_then(|c| c.first()).ok_or("missing model choice")?;
            let reason = choice.get("finish_reason").filter(|v| !v.is_null());
            let mut message = choice.get("message").ok_or("missing assistant message")?.clone();
            let cut = cut_finish(reason) && message["content"].as_str().is_some_and(|t| !t.trim().is_empty());
            if !cut { valid_finish(reason)?; }
            // The call arguments were cut off with the text: never executed.
            if cut { truncate_reply(&mut message); }
            if api == Api::Chat && tools_advertised {
                validate_chat_reply(&mut message, key)?;
            } else {
                validate_message(&message, key)?;
            }
            let progress = decoder.progress(&message, true, tx).await;
            *observed = decoder.usage.unwrap_or_default();
            progress?;
            decoder.cut = cut;
            if let Some(obj) = message.as_object_mut() {
                obj.remove("reasoning_content");
                obj.remove("reasoning");
                obj.remove("thinking");
                obj.remove("lyon_failed");
                obj.remove("lyon_elapsed_ms");
                obj.remove("lyon_interruption");
                obj.remove("lyon_thinking");
                obj.remove("lyon_thinking_ms");
                obj.remove("lyon_steering");
            }
            if let Some(text) = message["content"].as_str() { send_text(tx, &crate::render::Escape::default().filter(text)).await?; }
            Ok((message, usage))
        } else {
            if !buffer.is_empty() {
                let parsed = decoder.line(&buffer, tx).await;
                *observed = decoder.usage.unwrap_or_default();
                parsed?;
            }
            let event = decoder.event(tx).await;
            *observed = decoder.usage.unwrap_or_default();
            event?;
            if decoder.truncated() && !decoder.attempt_committed() {
                return Err(truncated_before_output(decoder.usage.unwrap_or_default()).into());
            }
            let usage = decoder.usage.unwrap_or_default();
            decoder.finish().map(|message| (message, usage))
        }
    }
}
