//! Recording on Linux with `parecord`.

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use urdevice_core::services::Grant;
use urdevice_core::services::mic::{MicCapture, MicHost, MicSink};
use urdevice_core::{CoreError, Result};

use super::CHUNK_BYTES;

pub(super) struct Recorder;

/// True when the sound server lists a microphone that is there: a source that is not the monitor
/// of an output, and whose ports are not all "not available" (a sound card with nothing plugged
/// into its microphone jack still lists a source).
pub(super) fn has_input() -> bool {
    Command::new("pactl")
        .args(["list", "sources"])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| lists_a_microphone(&String::from_utf8_lossy(&o.stdout)))
}

fn lists_a_microphone(text: &str) -> bool {
    text.split("Source #").skip(1).any(|block| {
        let is_monitor = block.lines().any(|l| {
            let l = l.trim();
            l.starts_with("Name:") && l.ends_with(".monitor")
                || l.starts_with("Monitor of Sink:") && !l.ends_with("n/a")
        });
        if is_monitor {
            return false;
        }
        let ports: Vec<&str> = block
            .lines()
            .skip_while(|l| l.trim() != "Ports:")
            .skip(1)
            .take_while(|l| !l.trim_start().starts_with("Active Port"))
            .collect();
        ports.is_empty() || ports.iter().any(|p| !p.contains("not available"))
    })
}

struct Running {
    child: Mutex<Option<Child>>,
    stopped: Arc<AtomicBool>,
}

impl MicCapture for Running {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl MicHost for Recorder {
    fn start(&self, grant: &Grant, sink: Arc<dyn MicSink>) -> Result<Arc<dyn MicCapture>> {
        tracing::info!(activity = grant.activity(), "sharing this microphone");
        spawn(sink, None)
    }
}

/// Start `parecord` and read its chunks into `sink`.
/// `device` is a PulseAudio source name; `None` is the default microphone.
fn spawn(sink: Arc<dyn MicSink>, device: Option<&str>) -> Result<Arc<dyn MicCapture>> {
    {
        let mut cmd = Command::new("parecord");
        if let Some(d) = device {
            cmd.arg(format!("--device={d}"));
        }
        let mut child = cmd
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=1",
                "--latency-msec=20",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| CoreError::Refused("capture_failed".into()))?;
        let Some(mut out) = child.stdout.take() else {
            let _ = child.kill();
            return Err(CoreError::Refused("capture_failed".into()));
        };
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        std::thread::Builder::new()
            .name("mic-record".into())
            .spawn(move || {
                let mut buf = vec![0u8; CHUNK_BYTES];
                while !flag.load(Ordering::Relaxed) {
                    if out.read_exact(&mut buf).is_err() {
                        if !flag.load(Ordering::Relaxed) {
                            sink.failed("capture_failed");
                        }
                        return;
                    }
                    if sink.ready() {
                        sink.push(buf.clone());
                    }
                }
            })
            .map_err(|_| CoreError::Refused("capture_failed".into()))?;
        Ok(Arc::new(Running {
            child: Mutex::new(Some(child)),
            stopped,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct Count(AtomicUsize);

    impl MicSink for Count {
        fn ready(&self) -> bool {
            true
        }
        fn push(&self, pcm: Vec<u8>) {
            assert_eq!(pcm.len(), CHUNK_BYTES);
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn failed(&self, _reason: &str) {}
    }

    /// A sound card with nothing in its microphone jack, and an output monitor.
    const NO_MIC: &str = r#"Source #54
	Name: alsa_output.pci-0000_30_00.6.analog-stereo.monitor
	Monitor of Sink: alsa_output.pci-0000_30_00.6.analog-stereo
		object.path = "alsa:acp:Generic_1:4:playback"
		api.alsa.path = "front:1"
		api.alsa.pcm.card = "1"
		api.alsa.pcm.stream = "playback"
		port.group = "playback"
		device.icon_name = "audio-card-analog"
		device.bus = "pci"
		audio.channels = "2"
		audio.position = "[ FL, FR ]"
		device.routes = "2"
		alsa.resolution_bits = "16"
		alsa.card = "1"
		alsa.card_name = "HD-Audio Generic"
		alsa.long_card_name = "HD-Audio Generic at 0xfcc80000 irq 73"
		alsa.driver_name = "snd_hda_intel"
		alsa.mixer_name = "Realtek ALC892"
		alsa.components = "HDA:10ec0892,14629c51,00100302"
		alsa.id = "Generic_1"
		device.api = "alsa"
		device.class = "monitor"
		alsa.class = "generic"
		alsa.subclass = "generic-mix"
		alsa.name = "ALC892 Analog"
		alsa.subdevice = "0"
		alsa.subdevice_name = "subdevice #0"
		alsa.device = "0"
		alsa.sync.id = "00000000:00000000:00000000:00000000"
		device.profile.name = "analog-stereo"
		device.profile.description = "Analog Stereo"
		card.profile.device = "4"
		device.id = "45"
		factory.name = "api.alsa.pcm.sink"
		node.pause-on-idle = "false"
		priority.driver = "1009"
		priority.session = "1009"
		media.class = "Audio/Sink"
		node.name = "alsa_output.pci-0000_30_00.6.analog-stereo"
		node.nick = "ALC892 Analog"
		device.description = "Ryzen HD Audio Controller"
		api.alsa.card.name = "HD-Audio Generic"
		api.alsa.card.longname = "HD-Audio Generic at 0xfcc80000 irq 73"
		factory.id = "19"
		clock.quantum-limit = "8192"
		client.id = "34"
		node.driver = "true"
		node.loop.name = "data-loop.0"
		library.name = "audioconvert/libspa-audioconvert"
		object.id = "54"
		object.serial = "54"
		node.max-latency = "16384/48000"
		api.alsa.period-size = "1024"
		api.alsa.period-num = "32"
		api.alsa.headroom = "0"
		device.enum.api = "udev"
		api.alsa.card = "1"
		device.plugged.usec = "37020474"
		device.bus_path = "pci-0000:30:00.6"
		sysfs.path = "/devices/pci0000:00/0000:00:08.1/0000:30:00.6/sound/card1"
		device.subsystem = "sound"
		device.vendor.id = "0x1022"
		device.vendor.name = "Advanced Micro Devices, Inc. [AMD]"
		device.product.id = "0x15e3"
		device.product.name = "Ryzen HD Audio Controller"
		device.name = "alsa_card.pci-0000_30_00.6"
		device.nick = "HD-Audio Generic"
		api.alsa.use-acp = "true"
		api.acp.auto-profile = "false"
		api.acp.auto-port = "false"
		api.dbus.ReserveDevice1.Priority = "-20"
		api.alsa.split-enable = "true"
		api.dbus.ReserveDevice1 = "Audio1"
		spa.object.id = "4"
		device.string = "1"
	Ports:
		analog-output-lineout: Line Out (type: Line, priority: 9000, availability group: Legacy 4, not available)
		analog-output-headphones: Headphones (type: Headphones, priority: 9900, availability group: Legacy 5, available)
	Active Port: analog-output-headphones
		pcm
Source #55
	Name: alsa_input.pci-0000_30_00.6.analog-stereo
	Monitor of Sink: n/a
		object.path = "alsa:acp:Generic_1:0:capture"
		api.alsa.path = "front:1"
		api.alsa.pcm.card = "1"
		api.alsa.pcm.stream = "capture"
		port.group = "capture"
		device.icon_name = "audio-card-analog"
		device.bus = "pci"
		audio.channels = "2"
		audio.position = "[ FL, FR ]"
		device.routes = "3"
		alsa.resolution_bits = "16"
		alsa.card = "1"
		alsa.card_name = "HD-Audio Generic"
		alsa.long_card_name = "HD-Audio Generic at 0xfcc80000 irq 73"
		alsa.driver_name = "snd_hda_intel"
		alsa.mixer_name = "Realtek ALC892"
		alsa.components = "HDA:10ec0892,14629c51,00100302"
		alsa.id = "Generic_1"
		device.api = "alsa"
		device.class = "sound"
		alsa.class = "generic"
		alsa.subclass = "generic-mix"
		alsa.name = "ALC892 Analog"
		alsa.subdevice = "0"
		alsa.subdevice_name = "subdevice #0"
		alsa.device = "0"
		alsa.sync.id = "00000000:00000000:00000000:00000000"
		device.profile.name = "analog-stereo"
		device.profile.description = "Analog Stereo"
		card.profile.device = "0"
		device.id = "45"
		factory.name = "api.alsa.pcm.source"
		node.pause-on-idle = "false"
		priority.driver = "2009"
		priority.session = "2009"
		media.class = "Audio/Source"
		node.name = "alsa_input.pci-0000_30_00.6.analog-stereo"
		node.nick = "ALC892 Analog"
		device.description = "Ryzen HD Audio Controller"
		api.alsa.card.name = "HD-Audio Generic"
		api.alsa.card.longname = "HD-Audio Generic at 0xfcc80000 irq 73"
		factory.id = "19"
		clock.quantum-limit = "8192"
		client.id = "34"
		node.driver = "true"
		node.loop.name = "data-loop.0"
		library.name = "audioconvert/libspa-audioconvert"
		object.id = "55"
		object.serial = "55"
		device.enum.api = "udev"
		api.alsa.card = "1"
		device.plugged.usec = "37020474"
		device.bus_path = "pci-0000:30:00.6"
		sysfs.path = "/devices/pci0000:00/0000:00:08.1/0000:30:00.6/sound/card1"
		device.subsystem = "sound"
		device.vendor.id = "0x1022"
		device.vendor.name = "Advanced Micro Devices, Inc. [AMD]"
		device.product.id = "0x15e3"
		device.product.name = "Ryzen HD Audio Controller"
		device.name = "alsa_card.pci-0000_30_00.6"
		device.nick = "HD-Audio Generic"
		api.alsa.use-acp = "true"
		api.acp.auto-profile = "false"
		api.acp.auto-port = "false"
		api.dbus.ReserveDevice1.Priority = "-20"
		api.alsa.split-enable = "true"
		api.dbus.ReserveDevice1 = "Audio1"
		spa.object.id = "4"
		device.string = "1"
	Ports:
		analog-input-front-mic: Front Microphone (type: Mic, priority: 8500, availability group: Legacy 1, not available)
		analog-input-rear-mic: Rear Microphone (type: Mic, priority: 8200, availability group: Legacy 2, not available)
		analog-input-linein: Line In (type: Line, priority: 8100, availability group: Legacy 3, not available)
	Active Port: analog-input-front-mic
		pcm
Source #884
	Name: alsa_output.pci-0000_30_00.1.hdmi-stereo.monitor
	Monitor of Sink: alsa_output.pci-0000_30_00.1.hdmi-stereo
		object.path = "alsa:acp:Generic:2:playback"
		api.alsa.path = "hdmi:0"
		api.alsa.pcm.card = "0"
		api.alsa.pcm.stream = "playback"
		port.group = "playback"
		device.icon_name = "audio-card-analog"
		device.bus = "pci"
		audio.channels = "2"
		audio.position = "[ FL, FR ]"
		iec958.codecs = "[\"PCM\"]"
		device.routes = "1"
		alsa.resolution_bits = "16"
		alsa.card = "0"
		alsa.card_name = "HD-Audio Generic"
		alsa.long_card_name = "HD-Audio Generic at 0xfcc88000 irq 72"
		alsa.driver_name = "snd_hda_intel"
		alsa.mixer_name = "ATI R6xx HDMI"
		alsa.components = "HDA:1002aa01,00aa0100,00100700"
		alsa.id = "Generic"
		device.api = "alsa"
		device.class = "monitor"
		alsa.class = "generic"
		alsa.subclass = "generic-mix"
		alsa.name = "22B2WG5"
		alsa.subdevice = "0"
		alsa.subdevice_name = "subdevice #0"
		alsa.device = "3"
		alsa.sync.id = "00000000:00000000:00000000:00000000"
		device.profile.name = "hdmi-stereo"
		device.profile.description = "Digital Stereo (HDMI)"
		card.profile.device = "2"
		device.id = "44"
		factory.name = "api.alsa.pcm.sink"
		node.pause-on-idle = "false"
		priority.driver = "696"
		priority.session = "696"
		media.class = "Audio/Sink"
		node.name = "alsa_output.pci-0000_30_00.1.hdmi-stereo"
		node.nick = "22B2WG5"
		device.description = "Renoir/Cezanne HDMI/DP Audio Controller"
		api.alsa.card.name = "HD-Audio Generic"
		api.alsa.card.longname = "HD-Audio Generic at 0xfcc88000 irq 72"
		factory.id = "19"
		clock.quantum-limit = "8192"
		client.id = "34"
		node.driver = "true"
		node.loop.name = "data-loop.0"
		library.name = "audioconvert/libspa-audioconvert"
		object.id = "53"
		object.serial = "884"
		device.enum.api = "udev"
		api.alsa.card = "0"
		device.plugged.usec = "36981234"
		device.bus_path = "pci-0000:30:00.1"
		sysfs.path = "/devices/pci0000:00/0000:00:08.1/0000:30:00.1/sound/card0"
		device.subsystem = "sound"
		device.vendor.id = "0x1002"
		device.vendor.name = "Advanced Micro Devices, Inc. [AMD/ATI]"
		device.product.id = "0x1637"
		device.product.name = "Renoir/Cezanne HDMI/DP Audio Controller"
		device.name = "alsa_card.pci-0000_30_00.1"
		device.nick = "HD-Audio Generic"
		api.alsa.use-acp = "true"
		api.acp.auto-profile = "false"
		api.acp.auto-port = "false"
		api.dbus.ReserveDevice1.Priority = "-20"
		api.alsa.split-enable = "true"
		api.dbus.ReserveDevice1 = "Audio0"
		spa.object.id = "2"
		device.string = "0"
	Ports:
		hdmi-output-0: HDMI / DisplayPort (type: HDMI, priority: 5900, availability group: Legacy 1, available)
	Active Port: hdmi-output-0
		pcm
"#;

    #[test]
    fn a_card_with_an_empty_jack_is_not_a_microphone() {
        assert!(!lists_a_microphone(NO_MIC));
        assert!(!lists_a_microphone(""));
    }

    #[test]
    fn a_usb_microphone_is_one() {
        let usb = "Source #70\n\tName: alsa_input.usb-Mic-00.mono-fallback\n\tMonitor of Sink: n/a\n\tPorts:\n\t\tanalog-input-mic: Microphone (type: Mic, priority: 8700, availability unknown)\n\tActive Port: analog-input-mic\n";
        assert!(lists_a_microphone(&format!("{NO_MIC}{usb}")));
    }

    /// Needs PipeWire or PulseAudio with `parecord`; records the default output's monitor:
    /// `cargo test -p urdevice-platform -- --ignored the_recorder_delivers`.
    #[test]
    #[ignore = "needs an audio session"]
    fn the_recorder_delivers_chunks_of_20_ms() {
        let sink = Arc::new(Count(AtomicUsize::new(0)));
        let cap = spawn(sink.clone(), Some("@DEFAULT_MONITOR@")).expect("start");
        std::thread::sleep(std::time::Duration::from_millis(1500));
        cap.stop();
        // About 75 chunks in 1.5 s; allow for the start-up.
        assert!(sink.0.load(Ordering::Relaxed) > 30);
    }
}
