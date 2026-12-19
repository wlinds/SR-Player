// Live stream addresses for Sveriges Radio channels
//
// The stream links in SR's channels API stopped working for almost every channel:
// they redirect to an HTML page instead of audio. SR's own website plays from
// live1.sr.se, so we build those addresses ourselves from the channel ID.

use crate::core::models::Channel;

const LIVE_STREAM_BASE: &str = "https://live1.sr.se";

/// Stream name on live1.sr.se for a channel ID, as used by sverigesradio.se/kanaler
fn stream_name(channel_id: u32) -> Option<&'static str> {
    let name = match channel_id {
        132 => "p1-aac-320",
        163 => "p2sm-aac-320", // P2 on FM (language and music)
        2562 => "p2-aac-320",  // P2 Musik
        164 => "p3-aac-320",
        166 => "p6-aac-320",
        200 => "p4jmtl-aac-320",
        201 => "p4kalm-aac-320",
        202 => "p4sorm-aac-320",
        203 => "p4jkpg-aac-320",
        204 => "p4vrml-aac-320",
        205 => "p4gotl-aac-320",
        206 => "p4sju-aac-320",
        207 => "p4malm-aac-320",
        208 => "p4skbg-aac-320",
        209 => "p4nbtn-aac-320",
        210 => "p4gavl-aac-320",
        211 => "p4krist-aac-320",
        212 => "p4gbg-aac-320",
        213 => "p4blek-aac-320",
        214 => "p4kron-aac-320",
        215 => "p4vbtn-aac-320",
        216 => "p4vnrl-aac-320",
        217 => "p4vstm-aac-320",
        218 => "p4uppl-aac-320",
        219 => "p4vast-aac-320",
        220 => "p4hall-aac-320",
        221 => "p4oreb-aac-320",
        222 => "p4ostg-aac-320",
        223 => "p4dala-aac-320",
        224 => "sameradion-aac-320",
        226 => "finska-aac-320",
        701 => "p4sth-aac-320",
        2576 => "dingata-aac-320",
        2755 => "knattekanalen-aac-320",
        4540 => "ekotdirekt-aac-320",
        4951 => "p4plus-aac-320",
        5283 => "p4digi-aac-128", // P4 Södertälje, not available in 320 kbit/s
        _ => return None,
    };
    Some(name)
}

/// Address to play for a channel. Falls back to the API's link for channels we don't know.
pub fn stream_url(channel: &Channel) -> String {
    match stream_name(channel.id) {
        Some(name) => format!("{}/{}", LIVE_STREAM_BASE, name),
        None => channel.live_audio.url.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::ChannelsResponse;

    // SR leaves out scheduleurl, xmltvid and pagination for some channels and queries
    const CHANNELS_JSON: &str = r#"{
        "copyright": "Copyright Sveriges Radio",
        "channels": [
            {"id": 164, "name": "P3", "image": "", "imagetemplate": "", "color": "21c0a6",
             "siteurl": "", "channeltype": "Rikskanal", "xmltvid": "p3.sr.se", "scheduleurl": "",
             "liveaudio": {"id": 164, "url": "https://example.test/p3", "statkey": ""}},
            {"id": 2383, "name": "SR Extra01", "image": "", "imagetemplate": "", "color": "",
             "siteurl": "", "channeltype": "Extrakanaler",
             "liveaudio": {"id": 2383, "url": "https://example.test/extra01", "statkey": ""}}
        ]
    }"#;

    #[test]
    fn known_channels_use_live_server_and_others_keep_api_link() {
        let response: ChannelsResponse = serde_json::from_str(CHANNELS_JSON).unwrap();
        assert_eq!(
            stream_url(&response.channels[0]),
            "https://live1.sr.se/p3-aac-320"
        );
        assert_eq!(
            stream_url(&response.channels[1]),
            "https://example.test/extra01"
        );
    }
}
