use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;
use tokio::sync::Notify;

struct MockService {
    url: String,
    first_resume_url: Option<String>,
    starts: AtomicUsize,
    start_requests: Mutex<Vec<Value>>,
    resumes: AtomicUsize,
    terminates: AtomicUsize,
    deny_start: bool,
    deny_terminate: bool,
    terminate_called: Notify,
    terminate_release: Option<Notify>,
    start_entered: Notify,
    start_release: Option<Notify>,
    data_key_challenges: Mutex<Vec<Option<String>>>,
}

impl MockService {
    fn new(url: String) -> Self {
        Self {
            url,
            first_resume_url: None,
            starts: AtomicUsize::new(0),
            start_requests: Mutex::default(),
            resumes: AtomicUsize::new(0),
            terminates: AtomicUsize::new(0),
            deny_start: false,
            deny_terminate: false,
            terminate_called: Notify::new(),
            terminate_release: None,
            start_entered: Notify::new(),
            start_release: None,
            data_key_challenges: Mutex::new(Vec::new()),
        }
    }
    async fn expect_one_termination(&self) {
        tokio::time::timeout(Duration::from_secs(3), self.terminate_called.notified())
            .await
            .expect("no TerminateSession request");
        assert_eq!(self.terminates.load(Ordering::SeqCst), 1);
    }

    fn info(&self, token: &str) -> SessionInfo {
        SessionInfo {
            id: "aws-session".into(),
            stream_url: self.url.clone(),
            token: token.into(),
        }
    }
}

#[async_trait::async_trait]
impl Service for MockService {
    async fn start(
        &self,
        request: Value,
        _cancelled: watch::Receiver<bool>,
    ) -> AppResult<SessionInfo> {
        self.start_requests.lock().unwrap().push(request);
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.start_entered.notify_one();
        if let Some(release) = &self.start_release {
            release.notified().await;
        }
        if self.deny_start {
            return Err(error("aws_api_failed"));
        }
        Ok(self.info("start-token"))
    }
    async fn resume(&self, previous: &SessionInfo) -> AppResult<SessionInfo> {
        assert_eq!(previous.id, "aws-session");
        let n = self.resumes.fetch_add(1, Ordering::SeqCst);
        let mut response = json!({"TokenValue": format!("resume-token-{n}")});
        if n == 0 {
            if let Some(url) = &self.first_resume_url {
                response["StreamUrl"] = json!(url);
            }
        }
        SessionInfo::from_response(response, Some(previous))
    }
    async fn terminate(&self, id: &str) -> AppResult<()> {
        assert_eq!(id, "aws-session");
        self.terminates.fetch_add(1, Ordering::SeqCst);
        self.terminate_called.notify_one();
        if let Some(release) = &self.terminate_release {
            release.notified().await;
        }
        if self.deny_terminate {
            return Err(error("aws_api_failed"));
        }
        Ok(())
    }
    async fn data_key(
        &self,
        key: &str,
        session: &str,
        target: &str,
        challenge: Option<&str>,
    ) -> AppResult<DataKey> {
        assert_eq!(key, "kms-test");
        assert_eq!(session, "aws-session");
        assert_eq!(target, "i-0123456789abcdef0");
        self.data_key_challenges
            .lock()
            .unwrap()
            .push(challenge.map(str::to_owned));
        Ok(DataKey {
            plaintext: (0..64).collect(),
            ciphertext: STANDARD.encode(b"encrypted-key"),
        })
    }
    async fn connect(&self, info: &SessionInfo) -> AppResult<Socket> {
        tokio_tungstenite::connect_async(&info.stream_url)
            .await
            .map(|(socket, _)| socket)
            .map_err(connect_error)
    }
}

fn connector() -> ConnectorSpec {
    ConnectorSpec::AwsNative {
        ssh: None,
        source_id: uuid::Uuid::new_v4().to_string(),
        region: "us-east-1".into(),
        instance_id: "i-0123456789abcdef0".into(),
        account_id: "123456789012".into(),
    }
}

fn event_sink() -> (SsmSink, mpsc::UnboundedReceiver<SsmOut>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Arc::new(move |_, event| {
            let _ = tx.send(event);
        }),
        rx,
    )
}

async fn accept(listener: &TcpListener, token: &str) -> Socket {
    let (tcp, _) = listener.accept().await.unwrap();
    let mut socket = tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
        .await
        .unwrap();
    let handshake = socket.next().await.unwrap().unwrap().into_text().unwrap();
    let handshake: Value = serde_json::from_str(&handshake).unwrap();
    assert_eq!(handshake["TokenValue"], token);
    assert_eq!(handshake["ClientVersion"], CLIENT_VERSION);
    socket
}

async fn read_frame(socket: &mut Socket) -> Frame {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            Message::Binary(bytes) => return Frame::decode(&bytes).unwrap(),
            Message::Ping(bytes) => socket.send(Message::Pong(bytes)).await.unwrap(),
            other => panic!("unexpected websocket message: {other:?}"),
        }
    }
}

async fn output_frame(socket: &mut Socket, sequence: i64, payload_type: u32, payload: Vec<u8>) {
    let mut frame = Frame::input(sequence, payload_type, payload);
    frame.message_type = "output_stream_data".into();
    socket
        .send(Message::Binary(frame.encode().unwrap().into()))
        .await
        .unwrap();
}

async fn ack_input(socket: &mut Socket, frame: &Frame) {
    socket
        .send(Message::Binary(
            frame.acknowledgement().encode().unwrap().into(),
        ))
        .await
        .unwrap();
}

async fn handshake(socket: &mut Socket, kms: bool) -> Option<Encryption> {
    handshake_with_challenge(socket, kms, None).await
}

async fn handshake_with_challenge(
    socket: &mut Socket,
    kms: bool,
    challenge: Option<&str>,
) -> Option<Encryption> {
    let mut actions = vec![
        json!({"ActionType":"SessionType","ActionParameters":{"SessionType":"Standard_Stream","Properties":{}}}),
    ];
    if kms {
        let mut parameters = json!({"KMSKeyId":"kms-test"});
        if let Some(challenge) = challenge {
            parameters["Challenge"] = challenge.into();
        }
        actions.push(json!({"ActionType":"KMSEncryption","ActionParameters":parameters}));
    }
    output_frame(
        socket,
        0,
        HANDSHAKE_REQUEST,
        serde_json::to_vec(&json!({"AgentVersion":"3.3.0.0","RequestedClientActions":actions}))
            .unwrap(),
    )
    .await;
    assert_eq!(read_frame(socket).await.message_type, "acknowledge");
    let response = read_frame(socket).await;
    assert_eq!(response.payload_type, HANDSHAKE_RESPONSE);
    assert_eq!(response.sequence, 0);
    let payload: Value = serde_json::from_slice(&response.payload).unwrap();
    assert_eq!(payload["Errors"], json!([]));
    ack_input(socket, &response).await;
    let encryption = if kms {
        assert_eq!(
            payload["ProcessedClientActions"][1]["ActionResult"]["ChallengeAcknowledgement"],
            challenge.is_some()
        );
        assert_eq!(
            payload["ProcessedClientActions"][1]["ActionResult"]["KMSCipherTextKey"],
            STANDARD.encode(b"encrypted-key")
        );
        let key: Vec<u8> = (0..64).collect();
        let agent = Encryption::new([&key[32..], &key[..32]].concat()).unwrap();
        let challenge = agent.encrypt(b"agent verifies the encryption key").unwrap();
        output_frame(
            socket,
            1,
            CHALLENGE_REQUEST,
            serde_json::to_vec(&json!({"Challenge":STANDARD.encode(challenge)})).unwrap(),
        )
        .await;
        assert_eq!(read_frame(socket).await.message_type, "acknowledge");
        let response = read_frame(socket).await;
        assert_eq!(response.payload_type, CHALLENGE_RESPONSE);
        let payload: Value = serde_json::from_slice(&response.payload).unwrap();
        assert_eq!(
            agent
                .decrypt(
                    &STANDARD
                        .decode(payload["Challenge"].as_str().unwrap())
                        .unwrap()
                )
                .unwrap(),
            b"agent verifies the encryption key"
        );
        ack_input(socket, &response).await;
        Some(agent)
    } else {
        None
    };
    output_frame(
        socket,
        if kms { 2 } else { 1 },
        HANDSHAKE_COMPLETE,
        b"{}".to_vec(),
    )
    .await;
    assert_eq!(read_frame(socket).await.message_type, "acknowledge");
    let size = read_frame(socket).await;
    assert_eq!(size.payload_type, SIZE);
    assert_eq!(
        serde_json::from_slice::<Value>(&size.payload).unwrap(),
        json!({"cols":80,"rows":24})
    );
    ack_input(socket, &size).await;
    encryption
}

async fn opened(service: Arc<MockService>, sink: SsmSink) -> SsmHandle {
    let (operation, _pending) = PendingOperation::new();
    let resource = open_with_service(
        service,
        uuid::Uuid::new_v4().to_string(),
        connector(),
        80,
        24,
        sink,
        operation,
    )
    .await
    .unwrap();
    let mut handle = None;
    resource
        .activate(|_, opened| {
            handle = Some(opened);
            Ok(())
        })
        .await
        .unwrap();
    handle.unwrap()
}

async fn next_data(events: &mut mpsc::UnboundedReceiver<SsmOut>) -> Vec<u8> {
    loop {
        match tokio::time::timeout(Duration::from_secs(8), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            SsmOut::Data(bytes) => return bytes,
            SsmOut::Error(error) => panic!("unexpected transport error: {error}"),
            SsmOut::Close => panic!("transport closed before data"),
        }
    }
}

#[tokio::test]
async fn websocket_shell_orders_output_preserves_bytes_and_terminates_once() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let (duplicate_seen, duplicate_acknowledged) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        let input = read_frame(&mut socket).await;
        assert_eq!(input.payload_type, OUTPUT);
        assert_eq!(input.payload, &[0, 0x1b, b'[', b'A', 0xff]);
        ack_input(&mut socket, &input).await;
        output_frame(&mut socket, 3, OUTPUT, b"second".to_vec()).await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        output_frame(&mut socket, 2, OUTPUT, b"first".to_vec()).await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        // Duplicate acknowledged output must not be displayed twice.
        output_frame(&mut socket, 2, OUTPUT, b"first".to_vec()).await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        duplicate_seen.send(()).unwrap();
        while let Some(message) = socket.next().await {
            if matches!(message, Ok(Message::Close(_))) {
                break;
            }
        }
    });
    let (sink, mut events) = event_sink();
    let handle = opened(service.clone(), sink).await;
    let mut capture = handle.capture.start("").unwrap();
    handle.write(&[0, 0x1b, b'[', b'A', 0xff]).unwrap();
    assert_eq!(next_data(&mut events).await, b"first");
    assert_eq!(next_data(&mut events).await, b"second");
    duplicate_acknowledged.await.unwrap();
    assert_eq!(capture.submit().unwrap().output, "firstsecond");
    handle.control.close().await.unwrap();
    handle.control.close().await.unwrap();
    assert_eq!(
        *service.start_requests.lock().unwrap(),
        [json!({"Target":"i-0123456789abcdef0"})]
    );
    service.expect_one_termination().await;
    assert!(handle.write(b"closed").is_err());
    server.await.unwrap();
}

async fn port_handshake(socket: &mut Socket, port: u16) {
    let action = json!({
        "ActionType":"SessionType",
        "ActionParameters":{"SessionType":"Port","Properties":{"portNumber":port.to_string()}}
    });
    let request = json!({"AgentVersion":"3.3.0.0","RequestedClientActions":[action]});
    output_frame(
        socket,
        0,
        HANDSHAKE_REQUEST,
        serde_json::to_vec(&request).unwrap(),
    )
    .await;
    assert_eq!(read_frame(socket).await.message_type, "acknowledge");
    let response = read_frame(socket).await;
    assert_eq!(response.payload_type, HANDSHAKE_RESPONSE);
    ack_input(socket, &response).await;
    output_frame(
        socket,
        1,
        HANDSHAKE_COMPLETE,
        br#"{"CustomerMessage":"Not part of the SSH stream"}"#.to_vec(),
    )
    .await;
    assert_eq!(read_frame(socket).await.message_type, "acknowledge");
}

// Stand in for the agent's stdio forwarding to the instance's sshd. Only
// payload type Output is a byte stream; a terminal resize would corrupt it.
async fn bridge_ssh_port(mut socket: Socket, mut ssh: DuplexStream, port: u16) {
    port_handshake(&mut socket, port).await;
    let mut seq = 2;
    let mut buffer = vec![0; INPUT_CHUNK];
    loop {
        tokio::select! {
            message = socket.next() => match message {
                Some(Ok(Message::Binary(bytes))) => {
                    let frame = Frame::decode(&bytes).unwrap();
                    if frame.message_type == "acknowledge" { continue; }
                    assert_eq!(frame.message_type, "input_stream_data");
                    assert_eq!(frame.payload_type, OUTPUT);
                    ssh.write_all(&frame.payload).await.unwrap();
                    ack_input(&mut socket, &frame).await;
                }
                Some(Ok(Message::Ping(bytes))) => socket.send(Message::Pong(bytes)).await.unwrap(),
                _ => break,
            },
            n = ssh.read(&mut buffer) => {
                let n = n.unwrap();
                if n == 0 { break; }
                output_frame(&mut socket, seq, OUTPUT, buffer[..n].to_vec()).await;
                seq += 1;
            },
        }
    }
}

#[tokio::test]
async fn ssh_port_authenticates_with_key_and_exchanges_shell_data() {
    use crate::commands::{lifecycle, session};
    use crate::models::Profile;
    use crate::ssh::{client, test_support};
    use crate::state::{SessionKind, SessionOwner};

    for (document, parameter) in [
        ("AWS-StartSSHSession", Some(2222)),
        ("ssh-session-mgmt", None),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Arc::new(MockService::new(format!(
            "ws://{}",
            listener.local_addr().unwrap()
        )));
        let dir = tempfile::tempdir().unwrap();
        let known_hosts = dir.path().join("known_hosts");
        let host = "i-0123456789abcdef0.us-east-1.123456789012.ssm";
        let port = parameter.unwrap_or(22);
        let (sshd, proxy) = tokio::io::duplex(65_536);
        let ssh_server = test_support::serve_echo_ssh(sshd, &known_hosts, host, port);
        let aws_server = tokio::spawn(async move {
            // A custom document may use a different port than the known_hosts identity.
            bridge_ssh_port(
                accept(&listener, "start-token").await,
                proxy,
                parameter.unwrap_or(2022),
            )
            .await;
        });
        let (app, mut events) = test_support::headless_host();
        let state = app.state();
        let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
        let id = uuid::Uuid::new_v4().to_string();
        let reservation =
            lifecycle::reserve_resource(state, &id, SessionKind::Ssh, owner.clone()).unwrap();
        let operation = reservation.pending_operation().unwrap();
        let target = "i-0123456789abcdef0";
        let credential = test_support::echo_ssh_credential();
        let params = client::ConnectParams {
            session_id: id.clone(),
            profile: Profile {
                id: format!("aws:{host}:{port}:{}", credential.id),
                name: target.into(),
                host: host.into(),
                port,
                credential_id: credential.id.clone(),
                bastion_profile_id: None,
                proxy: None,
                init_command: None,
                group_id: None,
                algorithms: Default::default(),
                terminal_encoding: Default::default(),
            },
            credential,
            app: app.clone(),
            owner: owner.clone(),
            cols: 80,
            rows: 24,
            bastion_chain: vec![],
            log_session_id: None,
            prompt_session_id: None,
            recording_path: None,
            known_hosts_path: known_hosts,
            timeout_secs: 5,
        };
        let (stream, control) =
            open_port_with_service(service.clone(), target, document, parameter, &operation)
                .await
                .unwrap();
        let connected = client::connect_with_stream(
            params,
            Some((stream, CleanupHandle::new(control), parameter)),
        )
        .await
        .unwrap();
        operation
            .finish_open(Ok((id.clone(), connected.handle)))
            .await
            .unwrap()
            .activate(|id, handle| {
                reservation.activate_returned(id, lifecycle::ReadySession::Ssh(handle))
            })
            .await
            .unwrap();
        let text = b"hello over native SSM\r\n";
        session::ssh_write(&owner, state, id.clone(), text.to_vec())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some((event, payload)) = events.recv().await {
                if event == format!("ssh:data:{id}") {
                    assert_eq!(STANDARD.decode(payload.as_str().unwrap()).unwrap(), text);
                    return;
                }
            }
            panic!("SSH channel closed before echo");
        })
        .await
        .unwrap();
        let status = crate::commands::status::session_status(state, &owner).unwrap();
        assert_eq!(
            json!(status.ssh),
            json!([{
                "session_id": id, "phase": "ready", "host": host, "port": parameter,
                "connected": true, "profile_id": null,
            }])
        );
        let (child, _) = lifecycle::reserve_sftp_child(state, &id, &owner).unwrap();
        let status = crate::commands::status::session_status(state, &owner).unwrap();
        assert_eq!(status.sftp[0].parent_ssh_id.as_ref(), Some(&id));
        drop(child);
        session::ssh_write(&owner, state, id.clone(), b"exit\n".to_vec())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            aws_server.await.unwrap();
            ssh_server.await.unwrap();
        })
        .await
        .unwrap();
        service.expect_one_termination().await;
        let mut request = json!({"Target":target,"DocumentName":document});
        if let Some(port) = parameter {
            request["Parameters"] = json!({"portNumber":[port.to_string()]});
        }
        assert_eq!(*service.start_requests.lock().unwrap(), [request]);
    }
}

#[tokio::test]
async fn port_rejects_a_shell_document_or_multiplexed_port_before_ssh() {
    for (session_type, properties) in [
        ("Standard_Stream", json!({})),
        ("Port", json!({"type":"LocalPortForwarding"})),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Arc::new(MockService::new(format!(
            "ws://{}",
            listener.local_addr().unwrap()
        )));
        let server = tokio::spawn(async move {
            let mut socket = accept(&listener, "start-token").await;
            let request = json!({"RequestedClientActions":[{"ActionType":"SessionType",
                "ActionParameters":{"SessionType":session_type,"Properties":properties}}]});
            output_frame(
                &mut socket,
                0,
                HANDSHAKE_REQUEST,
                serde_json::to_vec(&request).unwrap(),
            )
            .await;
        });
        let (operation, _pending) = PendingOperation::new();
        let result = open_port_with_service(
            service.clone(),
            "i-test",
            "custom-document",
            None,
            &operation,
        )
        .await;
        let err = result
            .err()
            .expect("wrong document must fail before handing a stream to SSH");
        assert_eq!(err.code(), "aws_ssm_protocol_error");
        assert!(operation.finish_open::<()>(Err(err)).await.is_err());
        service.expect_one_termination().await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn ssh_port_drains_writes_while_ssh_reader_is_backpressured() {
    const UPLOAD: usize = MAX_QUEUED_BYTES + MAX_WRITE;
    const DOWNLOAD: usize = MAX_WRITE + MAX_QUEUED_BYTES + INPUT_CHUNK;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let (blocked, wait_for_block) = oneshot::channel();
    let (closed, wait_for_close) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        port_handshake(&mut socket, 22).await;
        // Fill the duplex stream and output queue, then send one more frame.
        for i in 0..DOWNLOAD / INPUT_CHUNK {
            output_frame(
                &mut socket,
                2 + i as i64,
                OUTPUT,
                vec![i as u8; INPUT_CHUNK],
            )
            .await;
            assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        }
        blocked.send(()).unwrap();
        let mut received = Vec::new();
        while received.len() < UPLOAD {
            let frame = read_frame(&mut socket).await;
            assert_eq!(frame.payload_type, OUTPUT);
            received.extend_from_slice(&frame.payload);
            ack_input(&mut socket, &frame).await;
        }
        assert_eq!(received, vec![3; UPLOAD]);
        let mut end = Frame::input(0, 0, br#"{"SessionId":"aws-session"}"#.to_vec());
        end.message_type = "channel_closed".into();
        send(&mut socket, Message::Binary(end.encode().unwrap().into()))
            .await
            .unwrap();
        assert!(matches!(socket.next().await, Some(Ok(Message::Close(_)))));
        closed.send(()).unwrap();
    });
    let (operation, _pending) = PendingOperation::new();
    let (mut stream, control) = open_port_with_service(
        service.clone(),
        "i-test",
        "ssh-session-mgmt",
        None,
        &operation,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        wait_for_block.await.unwrap();
        // russh flushes its outgoing SSH packets before polling reads again.
        // This exceeds the unacknowledged queue, so ACKs must also progress.
        stream.write_all(&vec![3; UPLOAD]).await.unwrap();
        wait_for_close.await.unwrap();
        let mut output = Vec::new();
        stream.read_to_end(&mut output).await.unwrap();
        assert_eq!(output.len(), DOWNLOAD);
        for (i, chunk) in output.chunks(INPUT_CHUNK).enumerate() {
            assert!(chunk.iter().all(|byte| *byte == i as u8), "frame {i}");
        }
    })
    .await
    .expect("SSH writes stalled behind a full read buffer");
    server.await.unwrap();
    control.close().await.unwrap();
    assert_eq!(service.terminates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn full_port_reorder_buffer_only_acknowledges_retained_frames() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let (operation, _pending) = PendingOperation::new();
    let (opened, mut socket) = tokio::join!(
        open_port_with_service(service, "i-test", "ssh-session-mgmt", None, &operation),
        async {
            let mut socket = accept(&listener, "start-token").await;
            port_handshake(&mut socket, 22).await;
            socket
        }
    );
    let (mut stream, control) = opened.unwrap();
    // Withhold sequence 2 until the reorder buffer is full.
    let overflow = 3 + MAX_OUT_OF_ORDER as i64;
    for seq in 3..overflow {
        output_frame(&mut socket, seq, OUTPUT, vec![seq as u8]).await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
    }
    output_frame(&mut socket, overflow, OUTPUT, vec![overflow as u8]).await;
    // A duplicate already in the buffer can be ACKed. The overflow frame cannot.
    for seq in [3, 2, overflow, overflow, overflow + 1] {
        output_frame(&mut socket, seq, OUTPUT, vec![seq as u8]).await;
        let ack = read_frame(&mut socket).await;
        let body: Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(body["AcknowledgedMessageSequenceNumber"], seq);
    }
    let mut data = vec![0; overflow as usize];
    tokio::time::timeout(Duration::from_secs(3), stream.read_exact(&mut data))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(data, (2..=overflow as u8 + 1).collect::<Vec<_>>());
    control.close().await.unwrap();
}

#[tokio::test]
async fn closing_port_while_ssh_reader_is_backpressured_terminates_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService {
        terminate_release: Some(Notify::new()),
        ..MockService::new(format!("ws://{}", listener.local_addr().unwrap()))
    });
    let (blocked, wait_for_block) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        port_handshake(&mut socket, 22).await;
        output_frame(&mut socket, 2, OUTPUT, vec![1; MAX_WRITE + 1]).await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        blocked.send(()).unwrap();
        while let Some(Ok(_)) = socket.next().await {}
    });
    let (operation, _pending) = PendingOperation::new();
    let (mut stream, control) = open_port_with_service(
        service.clone(),
        "i-test",
        "ssh-session-mgmt",
        None,
        &operation,
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), wait_for_block)
        .await
        .expect("port stream never encountered backpressure")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), control.close())
        .await
        .expect("port close waited for AWS termination")
        .unwrap();
    service.expect_one_termination().await;
    tokio::time::timeout(Duration::from_secs(3), async {
        // The SSH side can observe EOF and the WebSocket server has lost its peer
        // while AWS still has not replied to TerminateSession.
        stream.read_to_end(&mut Vec::new()).await.unwrap();
        server.await.unwrap();
    })
    .await
    .expect("local port endpoint or WebSocket was retained");
    service.terminate_release.as_ref().unwrap().notify_one();
}

#[tokio::test]
async fn confirmed_remote_close_completes_cleanup_without_terminating_again() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let (end_session, ended) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        ended.await.unwrap();
        let mut frame = Frame::input(
            0,
            0,
            serde_json::to_vec(&json!({"SessionId":"aws-session"})).unwrap(),
        );
        frame.message_type = "channel_closed".into();
        send(&mut socket, Message::Binary(frame.encode().unwrap().into()))
            .await
            .unwrap();
        while let Some(Ok(message)) = socket.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    });
    let (sink, mut events) = event_sink();
    let handle = opened(service.clone(), sink).await;
    end_session.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await.unwrap() {
                SsmOut::Close => break,
                SsmOut::Error(error) => panic!("unexpected close error: {error}"),
                SsmOut::Data(_) => {}
            }
        }
    })
    .await
    .unwrap();
    handle.control.close().await.unwrap();
    handle.control.close().await.unwrap();
    assert_eq!(service.terminates.load(Ordering::SeqCst), 0);
    assert!(handle.write(b"closed").is_err());
    server.await.unwrap();
}

#[tokio::test]
async fn unbound_remote_close_cannot_bypass_termination() {
    for (payload, rejected) in [
        (json!({}), false),
        (json!({"SessionId":"another-session"}), true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = Arc::new(MockService::new(format!(
            "ws://{}",
            listener.local_addr().unwrap()
        )));
        let (end_session, ended) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut socket = accept(&listener, "start-token").await;
            handshake(&mut socket, false).await;
            ended.await.unwrap();
            let mut frame = Frame::input(0, 0, serde_json::to_vec(&payload).unwrap());
            frame.message_type = "channel_closed".into();
            send(&mut socket, Message::Binary(frame.encode().unwrap().into()))
                .await
                .unwrap();
            while let Some(Ok(message)) = socket.next().await {
                if matches!(message, Message::Close(_)) {
                    break;
                }
            }
        });
        let (sink, mut events) = event_sink();
        let handle = opened(service.clone(), sink).await;
        end_session.send(()).unwrap();
        let failure = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await.unwrap() {
                    SsmOut::Error(error) => break Some(error),
                    SsmOut::Close => break None,
                    SsmOut::Data(_) => {}
                }
            }
        })
        .await
        .unwrap();
        if rejected {
            assert_eq!(failure.unwrap().code(), "aws_ssm_protocol_error");
        } else {
            assert!(
                failure.is_none(),
                "legacy close without an ID must still end the stream"
            );
        }
        handle.control.close().await.unwrap();
        service.expect_one_termination().await;
        server.await.unwrap();
    }
}

#[tokio::test]
async fn retransmission_reuses_frame_identity_and_ack_cannot_remove_another_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(MaybeTlsStream::Plain(tcp))
            .await
            .unwrap();
        let first = read_frame(&mut socket).await;
        let resent = read_frame(&mut socket).await;
        assert_eq!(first.id, resent.id);
        assert_eq!(first.sequence, resent.sequence);
        assert_eq!(first.payload, resent.payload);
    });
    let (mut socket, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let mut protocol = Protocol::default();
    protocol.queue(OUTPUT, b"one".to_vec()).unwrap();
    protocol.flush(&mut socket).await.unwrap();
    let pending = protocol.outgoing.get_mut(&0).unwrap();
    pending.last_sent = Some(Instant::now() - RETRANSMIT_AFTER - Duration::from_secs(1));
    let original_id = pending.id;
    protocol.retransmit(&mut socket).await.unwrap();
    let wrong = Frame::input(0, OUTPUT, Vec::new()).acknowledgement();
    assert!(protocol.acknowledge(&wrong).is_err());
    assert!(protocol.outgoing.contains_key(&0));
    let mut correct = Frame::input(0, OUTPUT, Vec::new());
    correct.id = original_id;
    protocol.acknowledge(&correct.acknowledgement()).unwrap();
    assert!(protocol.outgoing.is_empty());
    server.await.unwrap();
}

#[tokio::test]
async fn reconcile_releases_local_shell_before_aws_responds_and_enforces_owner() {
    use crate::commands::{aws_ssm, lifecycle};
    use crate::state::{SessionKind, SessionOwner, SessionPhase};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService {
        terminate_release: Some(Notify::new()),
        deny_terminate: true,
        ..MockService::new(format!("ws://{}", listener.local_addr().unwrap()))
    });
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        while let Some(message) = socket.next().await {
            if matches!(message, Ok(Message::Close(_))) {
                break;
            }
        }
    });
    let (host, _events) = crate::ssh::test_support::headless_host();
    let state = host.state();
    let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
    let other = SessionOwner::Headless(uuid::Uuid::new_v4());
    let id = uuid::Uuid::new_v4().to_string();
    let reservation =
        lifecycle::reserve_resource(state, &id, SessionKind::Ssm, owner.clone()).unwrap();
    let operation = reservation.pending_operation().unwrap();
    let (sink, _events) = event_sink();
    let opened = open_with_service(
        service.clone(),
        id.clone(),
        connector(),
        80,
        24,
        sink,
        operation,
    )
    .await
    .unwrap();
    opened
        .activate(|id, handle| {
            reservation.activate_returned(id, lifecycle::ReadySession::Ssm(handle))
        })
        .await
        .unwrap();
    assert_eq!(
        aws_ssm::aws_ssm_write(other.clone(), state, id.clone(), b"bad".to_vec())
            .unwrap_err()
            .code(),
        "session_owner_mismatch"
    );
    assert_eq!(
        aws_ssm::aws_ssm_resize(other.clone(), state, id.clone(), 90, 30)
            .unwrap_err()
            .code(),
        "session_owner_mismatch"
    );
    assert_eq!(
        lifecycle::reconcile_owner(state, &other, vec![])
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(3),
            lifecycle::reconcile_owner(state, &owner, vec![])
        )
        .await
        .expect("reconcile waited for an AWS response")
        .unwrap(),
        1
    );
    service.expect_one_termination().await;
    assert!(!state.ssm_sessions.lock().unwrap().contains_key(&id));
    assert_eq!(
        state.lifecycle_sessions.lock().unwrap()[&id].phase(),
        SessionPhase::Closed
    );
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .expect("local WebSocket was retained")
        .unwrap();
    service.terminate_release.as_ref().unwrap().notify_one();
    assert_eq!(
        lifecycle::reconcile_owner(state, &owner, vec![])
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn kms_handshake_challenge_and_bidirectional_encryption() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let (exit_seen, exit_acknowledged) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        let agent = handshake(&mut socket, true).await.unwrap();
        let input = read_frame(&mut socket).await;
        assert_eq!(agent.decrypt(&input.payload).unwrap(), b"whoami\r");
        ack_input(&mut socket, &input).await;
        output_frame(
            &mut socket,
            3,
            OUTPUT,
            agent.encrypt(b"ssm-user\r\n").unwrap(),
        )
        .await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        output_frame(
            &mut socket,
            4,
            STDERR,
            agent.encrypt(b"stderr output\r\n").unwrap(),
        )
        .await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        output_frame(&mut socket, 5, EXIT_CODE, agent.encrypt(b"0").unwrap()).await;
        assert_eq!(read_frame(&mut socket).await.message_type, "acknowledge");
        exit_seen.send(()).unwrap();
        while let Some(message) = socket.next().await {
            if matches!(message, Ok(Message::Close(_))) {
                break;
            }
        }
    });
    let (sink, mut events) = event_sink();
    let handle = opened(service.clone(), sink).await;
    handle.write_line("whoami").unwrap();
    assert_eq!(next_data(&mut events).await, b"ssm-user\r\n");
    assert_eq!(next_data(&mut events).await, b"stderr output\r\n");
    exit_acknowledged.await.unwrap();
    handle.control.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn encrypted_exit_code_must_authenticate_before_it_is_accepted() {
    let key: Vec<u8> = (0..64).collect();
    let agent = Encryption::new([&key[32..], &key[..32]].concat()).unwrap();
    let mut protocol = Protocol {
        encryption: Some(Encryption::new(key).unwrap()),
        handshake_complete: true,
        ..Protocol::default()
    };
    let service = MockService::new(String::new());
    let (sink, _) = event_sink();
    let (output, _) = broadcast::channel(1);
    let mut channel = SessionChannel::Shell {
        id: "id".into(),
        cols: 80,
        rows: 24,
        input: mpsc::channel(1).1,
        output,
        sink,
    };
    let valid = Frame::input(0, EXIT_CODE, agent.encrypt(b"0").unwrap());
    let mut tampered = valid.clone();
    *tampered.payload.last_mut().unwrap() ^= 1;
    assert!(process_payload(
        &mut protocol,
        tampered,
        &service,
        "aws-session",
        "i-test",
        &mut channel
    )
    .await
    .is_err());
    process_payload(
        &mut protocol,
        valid,
        &service,
        "aws-session",
        "i-test",
        &mut channel,
    )
    .await
    .unwrap();
}

#[test]
fn kms_data_key_context_matches_agent_decryption_context() {
    let legacy = data_key_request("kms-test", "aws-session", "i-test", None);
    assert_eq!(
        legacy,
        json!({
            "KeyId":"kms-test", "NumberOfBytes":64,
            "EncryptionContext":{
                "aws:ssm:SessionId":"aws-session", "aws:ssm:TargetId":"i-test",
            },
        })
    );
    let challenged = data_key_request("kms-test", "aws-session", "i-test", Some("opaque+/=="));
    assert_eq!(
        challenged["EncryptionContext"],
        json!({
            "aws:ssm:SessionId":"aws-session", "aws:ssm:TargetId":"i-test",
            "aws:ssm:RandomChallenge":"opaque+/==",
        })
    );
}

#[tokio::test]
async fn kms_handshake_acknowledges_and_passes_agent_context_challenge() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        // New agents require this acknowledgement when
        // Kms.RequireKMSChallengeResponse is enabled. The helper also verifies
        // the subsequent encrypted challenge, which is a separate exchange.
        handshake_with_challenge(&mut socket, true, Some("agent-context-challenge+/=="))
            .await
            .unwrap();
        while let Some(message) = socket.next().await {
            if matches!(message, Ok(Message::Close(_))) {
                break;
            }
        }
    });
    let (sink, _) = event_sink();
    let handle = opened(service.clone(), sink).await;
    assert_eq!(
        *service.data_key_challenges.lock().unwrap(),
        [Some("agent-context-challenge+/==".into())]
    );
    handle.control.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn output_burst_does_not_starve_terminal_input() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let (begin, begin_burst) = oneshot::channel();
    let (input_seen, input_received) = oneshot::channel();
    let (stop, stop_server) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        begin_burst.await.unwrap();
        // Buffer a whole burst before flushing, so output remains ready while
        // the first output callback enqueues Ctrl-C on the client.
        for sequence in 2..514 {
            let mut frame = Frame::input(sequence, OUTPUT, vec![b'x']);
            frame.message_type = "output_stream_data".into();
            socket
                .feed(Message::Binary(frame.encode().unwrap().into()))
                .await
                .unwrap();
        }
        socket.flush().await.unwrap();
        let mut acknowledgements = 0;
        loop {
            let frame = read_frame(&mut socket).await;
            if frame.message_type == "acknowledge" {
                acknowledgements += 1;
                assert!(acknowledgements < 64, "output starved queued Ctrl-C");
            } else {
                assert_eq!(frame.payload_type, OUTPUT);
                assert_eq!(frame.payload, b"\x03");
                ack_input(&mut socket, &frame).await;
                input_seen.send(()).unwrap();
                break;
            }
        }
        stop_server.await.unwrap();
    });
    let handle_slot = Arc::new(Mutex::new(None::<SsmHandle>));
    let output_count = Arc::new(AtomicUsize::new(0));
    let sink_slot = handle_slot.clone();
    let sink: SsmSink = Arc::new(move |_, event| {
        if matches!(event, SsmOut::Data(_)) && output_count.fetch_add(1, Ordering::SeqCst) == 0 {
            sink_slot
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .write(b"\x03")
                .unwrap();
        }
    });
    let handle = opened(service, sink).await;
    *handle_slot.lock().unwrap() = Some(handle.clone());
    begin.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), input_received)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), handle.control.close())
        .await
        .expect("client cleanup timed out")
        .unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server close timed out")
        .unwrap();
}

#[tokio::test]
async fn disconnect_resumes_existing_shell_with_fresh_token_and_sequences() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rotated = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService {
        first_resume_url: Some(format!("ws://{}", rotated.local_addr().unwrap())),
        ..MockService::new(format!("ws://{}", listener.local_addr().unwrap()))
    });
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        let input = read_frame(&mut socket).await;
        // Deliberately lose the ACK and socket. The exact encrypted/binary
        // envelope, including UUID and sequence, must be replayed on resume.
        drop(socket);
        drop(listener);
        let mut resumed = accept(&rotated, "resume-token-0").await;
        let replay = read_frame(&mut resumed).await;
        assert_eq!(replay.id, input.id);
        drop(resumed);
        // The second ResumeSession omits StreamUrl. Its new token must be
        // presented at the rotated endpoint, not the original StartSession URL.
        let mut resumed = accept(&rotated, "resume-token-1").await;
        let replay = read_frame(&mut resumed).await;
        assert_eq!(replay.sequence, input.sequence);
        assert_eq!(replay.id, input.id);
        assert_eq!(replay.payload, input.payload);
        ack_input(&mut resumed, &replay).await;
        output_frame(&mut resumed, 2, OUTPUT, b"resumed".to_vec()).await;
        assert_eq!(read_frame(&mut resumed).await.message_type, "acknowledge");
        while let Some(message) = resumed.next().await {
            if matches!(message, Ok(Message::Close(_))) {
                break;
            }
        }
    });
    let (sink, mut events) = event_sink();
    let handle = opened(service.clone(), sink).await;
    handle.write(b"echo resumed\r").unwrap();
    assert_eq!(next_data(&mut events).await, b"resumed");
    assert_eq!(service.starts.load(Ordering::SeqCst), 1);
    assert_eq!(service.resumes.load(Ordering::SeqCst), 2);
    handle.control.close().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn unacknowledged_input_exhausts_one_resend_budget_across_live_connections() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        let input = read_frame(&mut socket).await;
        assert_eq!(input.payload, b"echo once\r");

        // Spend one retry on the original socket and the rest replaying the
        // same frame after network changes. No connection acknowledges it.
        for attempt in 0..MAX_RESENDS {
            if attempt > 0 {
                socket.close(None).await.unwrap();
                socket = accept(&listener, &format!("resume-token-{}", attempt - 1)).await;
            }
            socket.send(Message::Pong(Vec::new().into())).await.unwrap();
            let replay = read_frame(&mut socket).await;
            assert_eq!(replay.id, input.id);
            assert_eq!(replay.sequence, input.sequence);
            assert_eq!(replay.payload, input.payload);
        }
        // Keep the final socket alive so only the missing ACK can close it.
        while let Some(message) = socket.next().await {
            match message {
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(Message::Ping(bytes)) => socket.send(Message::Pong(bytes)).await.unwrap(),
                other => panic!("unexpected message after the last allowed resend: {other:?}"),
            }
        }
    });
    let (sink, mut events) = event_sink();
    let handle = opened(service.clone(), sink).await;
    handle.write(b"echo once\r").unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        server.await.unwrap();
        assert!(matches!(events.recv().await, Some(SsmOut::Close)));
    })
    .await
    .expect("input was never acknowledged, but the client kept retrying");
    assert_eq!(
        service.resumes.load(Ordering::SeqCst),
        (MAX_RESENDS - 1) as usize
    );
    assert!(handle.write(b"closed").is_err());
    handle.control.close().await.unwrap();
    service.expect_one_termination().await;
}

#[tokio::test]
async fn cancelling_before_dispatch_skips_start_and_termination() {
    let service = Arc::new(MockService::new("ws://127.0.0.1:1".into()));
    let (operation, pending) = PendingOperation::new();
    let cleanup = crate::resource::ResourceCleanup::pending(pending);
    let (sink, _) = event_sink();
    let opened = open_with_service(
        service.clone(),
        uuid::Uuid::new_v4().to_string(),
        connector(),
        80,
        24,
        sink,
        operation,
    )
    .await;
    assert_eq!(opened.err().unwrap().code(), "aws_ssm_open_cancelled");
    cleanup.finish().await.unwrap();
    assert_eq!(service.starts.load(Ordering::SeqCst), 0);
    assert_eq!(service.terminates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cancelling_during_credential_lookup_skips_the_aws_request() {
    let dir = tempfile::tempdir().unwrap();
    let state = isolated_state(dir.path());
    let service = AwsService::new(
        state.aws_auth.clone(),
        &uuid::Uuid::new_v4().to_string(),
        "us-east-1",
        "123456789012",
    );
    let (cancel, cancelled) = watch::channel(false);
    let mut start = service.start(json!({"Target":"i-test"}), cancelled);
    assert!(futures_util::poll!(&mut start).is_pending());
    cancel.send_replace(true);
    assert_eq!(start.await.err().unwrap().code(), "aws_ssm_open_cancelled");
}

#[tokio::test]
async fn cancelled_opener_releases_locally_before_late_start_response() {
    let service = Arc::new(MockService {
        start_release: Some(Notify::new()),
        ..MockService::new("ws://127.0.0.1:1".into())
    });
    let (operation, pending) = PendingOperation::new();
    let (sink, _) = event_sink();
    let task_service = service.clone();
    let opener = tokio::spawn(async move {
        open_with_service(
            task_service,
            uuid::Uuid::new_v4().to_string(),
            connector(),
            80,
            24,
            sink,
            operation,
        )
        .await
    });
    tokio::time::timeout(Duration::from_secs(3), service.start_entered.notified())
        .await
        .expect("StartSession was not dispatched");
    let cleanup = crate::resource::ResourceCleanup::pending(pending);
    opener.abort();
    assert!(matches!(opener.await, Err(error) if error.is_cancelled()));
    tokio::time::timeout(Duration::from_secs(3), cleanup.finish())
        .await
        .expect("local cleanup waited for the cancelled StartSession request")
        .unwrap();
    assert!(cleanup.is_finished());
    assert_eq!(service.terminates.load(Ordering::SeqCst), 0);
    service.start_release.as_ref().unwrap().notify_one();
    assert_eq!(service.starts.load(Ordering::SeqCst), 1);
    service.expect_one_termination().await;
}

#[tokio::test]
async fn failed_open_preserves_original_error_and_releases_locally() {
    for deny_start in [true, false] {
        let service = Arc::new(MockService {
            deny_start,
            deny_terminate: true,
            ..MockService::new("ws://127.0.0.1:1".into())
        });
        let (operation, pending) = PendingOperation::new();
        let (sink, _) = event_sink();
        let error = open_with_service(
            service.clone(),
            uuid::Uuid::new_v4().to_string(),
            connector(),
            80,
            24,
            sink,
            operation,
        )
        .await
        .err()
        .expect("session must not open");
        let cleanup = crate::resource::ResourceCleanup::pending(pending);
        cleanup.finish().await.unwrap();
        assert!(cleanup.is_finished());
        if deny_start {
            assert_eq!(error.code(), "aws_api_failed");
            assert_eq!(service.terminates.load(Ordering::SeqCst), 0);
        } else {
            assert_eq!(error.code(), "aws_ssm_connect_failed");
            service.expect_one_termination().await;
        }
    }
}

#[test]
fn stream_endpoint_is_bound_to_region_session_and_tls() {
    for region in ["us-east-1", "us-gov-west-1", "cn-north-1"] {
        let suffix = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        let url = format!(
            "wss://ssmmessages.{region}.{suffix}/v1/data-channel/session?role=publish_subscribe"
        );
        validate_stream_url(&url, region, "session").unwrap();
        assert!(validate_stream_url(&url, region, "other").is_err());
    }
    for url in [
        "ws://ssmmessages.us-east-1.amazonaws.com/v1/data-channel/session",
        "wss://evil.example/v1/data-channel/session",
        "wss://ssmmessages.us-east-1.amazonaws.com.evil.example/v1/data-channel/session",
    ] {
        assert!(validate_stream_url(url, "us-east-1", "session").is_err());
    }
}

#[test]
fn cleanup_retains_original_principal_after_logout_and_identity_change() {
    fn credentials(arn: &str, key: &str) -> AwsCredentials {
        AwsCredentials {
            access_key_id: key.into(),
            secret_access_key: "secret".into(),
            session_token: "token".into(),
            account_id: "123456789012".into(),
            arn: arn.into(),
            expires_at: u64::MAX,
        }
    }
    let lease = CredentialLease {
        account_id: "123456789012".into(),
        cached: Mutex::new(None),
    };
    assert!(lease
        .cleanup_fallback(Err(error("aws_login_required")))
        .is_err());
    lease
        .remember(credentials(
            "arn:aws:iam::123456789012:user/original",
            "old",
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    // A legitimate refresh updates the cleanup credential's expiration/key.
    lease
        .remember(credentials(
            "arn:aws:iam::123456789012:user/original",
            "renewed",
        ))
        .unwrap_or_else(|e| panic!("{e}"));
    let relogin = lease.remember(credentials(
        "arn:aws:iam::123456789012:user/other",
        "different",
    ));
    assert!(matches!(&relogin, Err(error) if error.code() == "aws_ssm_identity_changed"));
    let cleanup = lease
        .cleanup_fallback(relogin)
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(cleanup.access_key_id, "renewed");
    assert_eq!(cleanup.arn, "arn:aws:iam::123456789012:user/original");
    let after_logout = lease
        .cleanup_fallback(Err(error("aws_login_required")))
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(after_logout.access_key_id, "renewed");
}

fn isolated_state(dir: &std::path::Path) -> Arc<crate::state::AppState> {
    Arc::new(
        crate::state::AppState::open_with_services(
            dir.to_owned(),
            crate::state::NativeServices {
                keyring: None,
                #[cfg(any(windows, macos, linux, ohos))]
                serial: crate::terminal::serial::native_backend().unwrap(),
            },
        )
        .unwrap(),
    )
}

#[derive(Clone, Copy)]
enum SourceChange {
    Disable,
    Logout,
    Remove,
}

async fn assert_source_change_keeps_connected_shell(change: SourceChange) {
    use crate::commands::{aws_signin, aws_ssm, discovery, lifecycle};
    use crate::models::{DynamicDiscoveryConfig, DynamicDiscoverySource};
    use crate::state::{SessionKind, SessionOwner};

    let dir = tempfile::tempdir().unwrap();
    let state = isolated_state(dir.path());
    let connector = connector();
    let ConnectorSpec::AwsNative {
        source_id: source, ..
    } = connector.clone()
    else {
        unreachable!()
    };
    let mut config = DynamicDiscoverySource {
        id: source.clone(),
        name: "SSM fixture".into(),
        enabled: true,
        config: DynamicDiscoveryConfig::AwsNative {
            region: "us-east-1".into(),
            only_ssm_available: false,
        },
    };
    discovery::save_dynamic_discovery_sources_async(state.clone(), vec![config.clone()])
        .await
        .unwrap();
    let credential_key = crate::aws::auth::credential_key(&source);
    state
        .secret_store
        .set(&credential_key, "fixture grant")
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service = Arc::new(MockService::new(format!(
        "ws://{}",
        listener.local_addr().unwrap()
    )));
    let server = tokio::spawn(async move {
        let mut socket = accept(&listener, "start-token").await;
        handshake(&mut socket, false).await;
        let input = read_frame(&mut socket).await;
        ack_input(&mut socket, &input).await;
        output_frame(&mut socket, 2, OUTPUT, input.payload).await;
        while let Some(message) = socket.next().await {
            if matches!(message, Ok(Message::Close(_))) {
                break;
            }
        }
    });
    let owner = SessionOwner::Headless(uuid::Uuid::new_v4());
    let id = uuid::Uuid::new_v4().to_string();
    let reservation =
        lifecycle::reserve_resource(&state, &id, SessionKind::Ssm, owner.clone()).unwrap();
    let (sink, mut events) = event_sink();
    open_with_service(
        service.clone(),
        id.clone(),
        connector,
        80,
        24,
        sink,
        reservation.pending_operation().unwrap(),
    )
    .await
    .unwrap()
    .activate(|id, handle| reservation.activate_returned(id, lifecycle::ReadySession::Ssm(handle)))
    .await
    .unwrap();

    match change {
        SourceChange::Disable => {
            config.enabled = false;
            discovery::save_dynamic_discovery_sources_async(state.clone(), vec![config])
                .await
                .unwrap();
            let snapshot = discovery::discover_dynamic_targets(&state, None)
                .await
                .unwrap();
            assert!(snapshot.targets.is_empty() && snapshot.errors.is_empty());
            assert_eq!(
                state.secret_store.get(&credential_key).unwrap().as_deref(),
                Some("fixture grant")
            );
        }
        SourceChange::Remove => {
            discovery::save_dynamic_discovery_sources_async(state.clone(), vec![])
                .await
                .unwrap();
        }
        SourceChange::Logout => {
            aws_signin::aws_signin_logout(&state, source.clone())
                .await
                .unwrap();
        }
    }
    assert_eq!(
        discovery::list_dynamic_discovery_sources(&state)
            .unwrap()
            .is_empty(),
        matches!(change, SourceChange::Remove)
    );
    if !matches!(change, SourceChange::Disable) {
        assert!(state.secret_store.get(&credential_key).unwrap().is_none());
        let host = crate::emitter::Host::new(state.clone(), Arc::new(|_, _| true));
        let err = aws_ssm::aws_ssm_open(
            host,
            owner.clone(),
            &state,
            source,
            "us-east-1".into(),
            "i-0123456789abcdef0".into(),
            "123456789012".into(),
            80,
            24,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "aws_login_required");
    }

    aws_ssm::aws_ssm_write(
        owner.clone(),
        &state,
        id.clone(),
        b"still connected".to_vec(),
    )
    .unwrap();
    assert_eq!(next_data(&mut events).await, b"still connected");
    assert_eq!(service.terminates.load(Ordering::SeqCst), 0);
    aws_ssm::aws_ssm_close(owner, &state, id).await.unwrap();
    service.expect_one_termination().await;
    server.await.unwrap();
}

#[tokio::test]
async fn logout_forgets_credentials_but_keeps_connected_shell() {
    assert_source_change_keeps_connected_shell(SourceChange::Logout).await;
}

#[tokio::test]
async fn source_deletion_forgets_credentials_but_keeps_connected_shell() {
    assert_source_change_keeps_connected_shell(SourceChange::Remove).await;
}

#[tokio::test]
async fn disabling_source_skips_discovery_but_keeps_connected_shell() {
    assert_source_change_keeps_connected_shell(SourceChange::Disable).await;
}
