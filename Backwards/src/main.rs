use cpal::{
	default_host,
	traits::{DeviceTrait, HostTrait, StreamTrait},
	SampleFormat,
};
use serde::Deserialize;
use serde_json::from_str;
use std::{
	env,
	f32::consts,
	fs,
	io::Write,
	iter::repeat,
	process::{exit, Child, Command, Stdio},
	sync::{Arc, Mutex},
	time::Duration,
};
use tauri::{
	command, AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindowBuilder, WindowEvent,
};
use tokio::{task::JoinHandle, time::sleep};
struct Context {
	audio: Audio,
	cancel: Arc<Mutex<Option<JoinHandle<()>>>>,
	piper: Mutex<Option<Child>>,
}
#[derive(Deserialize)]
struct Config {
	piper_model: String,
	piper_sample_rate: String,
}
struct Audio {
	mute: Mutex<bool>,
	sample_rate: u32,
	active_tones: Arc<Mutex<Vec<Tone>>>,
	_stream: Option<cpal::Stream>,
}
struct Tone {
	samples: Box<[f32]>,
	current: usize,
}
impl Iterator for Tone {
	type Item = f32;
	fn next(&mut self) -> Option<f32> {
		let s = self.samples.get(self.current)?;
		self.current += 1;
		Some(*s)
	}
}
#[derive(Default)]
struct Profile {
	freq: f32,
	gain: f32,
	start: f32,
	stop: f32,
	wave: &'static str,
}
impl Profile {
	fn new() -> Self {
		Self {
			gain: 0.3,
			wave: "sine",
			..Default::default()
		}
	}
}
fn write_audio(output: &mut [f32], tones: &Arc<Mutex<Vec<Tone>>>, channels: usize) {
	let mut tones = tones.lock().unwrap();
	let mut frames = output.chunks_exact_mut(channels);
	while let Some(frame) = frames.next() {
		let mut mixed = 0.0;
		let mut i = 0;
		while i < tones.len() {
			if let Some(s) = tones[i].next() {
				mixed += s;
			}
			i += 1;
		}
		frame.fill(mixed);
	}
	tones.retain(|tone| tone.current < tone.samples.len());
}
impl Audio {
	fn new() -> Self {
		let host = default_host();
		let device = host.default_output_device().unwrap();
		let config = device.default_output_config().unwrap();
		let sample_rate = config.sample_rate();
		let channels = config.channels() as usize;
		let format = config.sample_format();
		let active_tones = Arc::new(Mutex::new(Vec::<Tone>::new()));
		let tones_ptr = active_tones.clone();
		let stream = if let SampleFormat::F32 = format {
			device
				.build_output_stream(
					config.into(),
					move |data: &mut [f32], _| write_audio(data, &tones_ptr, channels),
					|err| eprintln!("Stream error: {}", err),
					None,
				)
				.ok()
		} else {
			None
		};
		if let Some(s) = &stream {
			let _ = s.play();
		}
		Self {
			mute: Mutex::new(false),
			sample_rate,
			active_tones,
			_stream: stream,
		}
	}
	fn oscillate(&self, p: Profile) {
		if *self.mute.lock().unwrap() {
			return;
		}
		let sr = self.sample_rate as f32;
		let start_sz = (p.start * sr) as usize;
		let len = ((p.stop * sr) as usize).saturating_sub(start_sz);
		let mut samples = Vec::with_capacity(start_sz + len);
		samples.extend(repeat(0.0).take(start_sz));
		let phase_step = p.freq * 2.0 * consts::PI / sr;
		let mut i = 0;
		while i < len {
			let s = if p.wave == "sine" {
				let prog = i as f32 / len as f32;
				let gain = p.gain * (0.001 / p.gain).powf(prog);
				(i as f32 * phase_step).sin() * gain
			} else {
				(((i as f32 * p.freq / sr).fract() * 2.0) - 1.0) * p.gain
			};
			samples.push(s);
			i += 1;
		}
		let tone = Tone {
			samples: samples.into_boxed_slice(),
			current: 0,
		};
		self.active_tones.lock().unwrap().push(tone);
	}
}
fn pipe_piper(config: &Config) -> Option<Child> {
	if config.piper_model.is_empty() {
		return None;
	}
	let mut proc = Command::new("piper-tts")
		.args([
			"--model",
			&config.piper_model,
			"--sentence_silence",
			"0",
			"--output-raw",
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.spawn()
		.ok()?;
	let stdout = proc.stdout.take()?;
	Command::new("pw-cat")
		.args([
			"--playback",
			"--rate",
			&config.piper_sample_rate,
			"--channels",
			"1",
			"--latency",
			"50ms",
			"--raw",
			"-",
		])
		.stdin(stdout)
		.spawn()
		.ok()?;
	Some(proc)
}
type CmdRes = Result<(), ()>;
#[command]
async fn sound(audio: bool, ctx: State<'_, Context>) -> CmdRes {
	*ctx.audio.mute.lock().unwrap() = !audio;
	Ok(())
}
#[command]
async fn play_press(ctx: State<'_, Context>) -> CmdRes {
	ctx.audio.oscillate(Profile {
		freq: 540.0,
		stop: 0.08,
		..Profile::new()
	});
	Ok(())
}
#[command]
async fn play_alert(ctx: State<'_, Context>) -> CmdRes {
	let (mut a, mut b, inc) = (0.0, 13.0, 9.0);
	while a < 68.0 {
		ctx.audio.oscillate(Profile {
			freq: 1600.0,
			start: a / 100.0,
			stop: b / 100.0,
			..Profile::new()
		});
		a += inc;
		b += inc;
	}
	Ok(())
}
#[command]
async fn play_buzzer(ctx: State<'_, Context>) -> CmdRes {
	ctx.audio.oscillate(Profile {
		freq: 140.0,
		gain: 0.15,
		stop: 0.6,
		wave: "saw",
		..Profile::new()
	});
	Ok(())
}
#[command]
async fn cancel(ctx: State<'_, Context>) -> CmdRes {
	let handle = ctx.cancel.lock().unwrap().take();
	if let Some(h) = handle {
		h.abort();
		let _ = h.await;
	}
	if ctx.piper.lock().unwrap().is_none() {
		let _ = Command::new("spd-say").arg("-C").status();
	}
	Ok(())
}
#[command]
async fn speak(txt: String, ctx: State<'_, Context>) -> CmdRes {
	if let Ok(mut lock) = ctx.piper.lock() {
		if let Some(stdin) = lock.as_mut().and_then(|proc| proc.stdin.as_mut()) {
			let _ = writeln!(stdin, "{} .", txt);
			let _ = stdin.flush();
			return Ok(());
		}
	}
	let _ = Command::new("spd-say")
		.args(["-r", "10", "-t", "female2", &txt])
		.spawn();
	Ok(())
}
#[command]
async fn run_block(limit: i32, time_rate: u64, app: AppHandle, ctx: State<'_, Context>) -> CmdRes {
	let mut token = ctx.cancel.lock().unwrap();
	if let Some(h) = token.take() {
		h.abort();
	}
	let handle = tokio::spawn(async move {
		sleep(Duration::from_millis(1500)).await;
		let mut i = 0;
		while i < limit {
			let _ = app.emit("show", i);
			sleep(Duration::from_millis(time_rate)).await;
			i += 1;
		}
		let _ = app.emit("panel", ());
	});
	*token = Some(handle);
	Ok(())
}
fn main() {
	let config_json = {
		let p = env::current_exe().unwrap_or_default();
		let c = p.parent().unwrap_or(&p).join("config.json");
		fs::read_to_string(c)
			.unwrap_or_else(|_| include_str!("../frontend/config.json").to_string())
	};
	let check_speech = {
		env::var_os("PATH").map_or(false, |path| {
			env::split_paths(&path).any(|p| p.join("spd-say").exists())
		})
	};
	let init_js = format!(
		r#"window.memoryTask = {{ config: {}, speechAPI: {} }}"#,
		config_json, check_speech,
	);
	let config: Config = from_str(&config_json).unwrap();
	let ctx = Context {
		audio: Audio::new(),
		cancel: Arc::new(Mutex::new(None)),
		piper: Mutex::new(pipe_piper(&config)),
	};
	tauri::Builder::default()
		.manage(ctx)
		.setup(move |app| {
			WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
				.initialization_script(&init_js)
				.title(app.config().product_name.clone().unwrap())
				.visible(false)
				.inner_size(915.0, 610.0)
				.maximized(true)
				.build()?;
			Ok(())
		})
		.on_window_event(|window, event| {
			if let WindowEvent::CloseRequested { .. } = event {
				let ctx = window.state::<Context>();
				if let Some(mut proc) = ctx.piper.lock().unwrap().take() {
					let _ = proc.kill();
				}
				exit(0);
			}
		})
		.invoke_handler(tauri::generate_handler![
			sound,
			play_press,
			play_alert,
			play_buzzer,
			speak,
			cancel,
			run_block,
		])
		.run(tauri::generate_context!())
		.unwrap();
}
