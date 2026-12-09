use code_engine::schema::{ApprovalDecision, QuestionAnswer, QuestionSpec};
use std::ptr::{null, null_mut};
use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

// A same-user process may be able to attach to the console and inject input.
// Starting managed children without a console does not authenticate responses.
pub(crate) fn headless_approval_denial(reason: &str) -> ApprovalDecision {
    ApprovalDecision::Deny {
        feedback: format!(
            "{reason}: user unavailable: headless approval prompts are disabled on Windows"
        ),
    }
}

pub(crate) fn headless_question_answer(spec: &QuestionSpec) -> QuestionAnswer {
    QuestionAnswer {
        id: spec.id.clone(),
        text: Some("user unavailable".into()),
        ..Default::default()
    }
}

pub(crate) fn open_browser(url: &str) -> bool {
    if !(url.starts_with("https://") || url.starts_with("http://")) || url.contains('\0') {
        return false;
    }
    let url: Vec<u16> = url.encode_utf16().chain([0]).collect();
    // SAFETY: the URL is NUL-terminated and stays live for the call.
    let status = unsafe {
        ShellExecuteW(
            null_mut(),
            null(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    status as isize > 32
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_engine::schema::QuestionKind;

    #[test]
    fn headless_approval_is_denied() {
        let ApprovalDecision::Deny { feedback } = headless_approval_denial("manual approval")
        else {
            panic!("Windows headless approvals must be denied");
        };
        assert!(feedback.starts_with("manual approval: user unavailable"));
    }

    #[test]
    fn headless_question_reports_the_user_unavailable() {
        let spec = QuestionSpec {
            id: "q1".into(),
            text: "Proceed?".into(),
            kind: QuestionKind::Boolean,
            options: vec![],
            multi_select: false,
            allow_other: false,
        };
        let answer = headless_question_answer(&spec);
        assert_eq!(
            serde_json::to_value(answer).unwrap(),
            serde_json::json!({"id": "q1", "text": "user unavailable"})
        );
    }
}
