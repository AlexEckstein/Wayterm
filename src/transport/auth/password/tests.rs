use super::*;

fn prompt(text: &str, echo: bool) -> ChallengePrompt {
    ChallengePrompt {
        prompt: text.into(),
        echo,
    }
}

#[test]
fn only_a_hidden_account_password_prompt_is_recognised() {
    for text in [
        "Password: ",
        "password:",
        "PASSWORD",
        "Password for alex@db.example:",
        "(alex@newton) Password:",
        "(current) UNIX password: ",
    ] {
        assert!(is_password_prompt(&prompt(text, false)), "{text}");
        assert!(!is_password_prompt(&prompt(text, true)), "{text} echoed");
    }
    for text in [
        "Verification code: ",
        "One-time password (OATH) for `alex': ",
        "One time password:",
        "OTP password:",
        "TOTP password:",
        "HOTP password: ",
        "OATH password:",
        "2FA password:",
        "MFA password:",
        "Password & verification code: ",
        "SMS password:",
        "Enter the password shown on your token:",
        "New password: ",
        "Retype new password: ",
        "Passcode or option (1-3): ",
        "PIN: ",
        "",
    ] {
        assert!(!is_password_prompt(&prompt(text, false)), "{text}");
    }
}
