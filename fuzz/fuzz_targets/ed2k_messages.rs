#![no_main]

use libfuzzer_sys::fuzz_target;
use shaul_ed2k::{protocol, tags};

fuzz_target!(|data: &[u8]| {
    let Some((&selector, payload)) = data.split_first() else {
        return;
    };
    match selector % 12 {
        0 => {
            let _ = tags::parse_tags(payload);
        }
        1 => {
            let _ = protocol::parse_hello(payload);
        }
        2 => {
            let _ = protocol::parse_hello_answer(payload);
        }
        3 => {
            let _ = protocol::parse_emule_info(payload);
        }
        4 => {
            let _ = protocol::parse_found_sources(payload);
        }
        5 => {
            let _ = protocol::parse_hashset_answer(payload);
        }
        6 => {
            let _ = protocol::parse_sending_part_32(payload);
            let _ = protocol::parse_sending_part_64(payload);
        }
        7 => {
            let _ = protocol::parse_file_status(payload);
            let _ = protocol::parse_id_change(payload);
        }
        8 => {
            let _ = protocol::parse_sources_answer2(payload);
        }
        9 => {
            let _ = protocol::parse_hashset_answer2(payload);
        }
        10 => {
            let _ = protocol::parse_aich_answer(payload, false);
            let _ = protocol::parse_aich_answer(payload, true);
        }
        _ => {
            let _ = protocol::parse_queue_ranking(payload);
            let _ = protocol::parse_file_req_ans_no_file(payload);
        }
    }
});
