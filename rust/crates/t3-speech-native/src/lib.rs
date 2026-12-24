//! Safe interface to the prebuilt speech libraries. They are loaded at run time, in the speech
//! worker process only: a crash or a hang in one of them never reaches the server.

pub mod transcribe;
