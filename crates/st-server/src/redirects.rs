use axum::{Router, response::Redirect, routing::any};
use st_core::AppState;

// Express prefix mounts: the suffix and query are discarded, even for :folder.
const REDIRECTS: [(&str, &str); 50] = [
    ("/createcharacter", "/api/characters/create"),
    ("/renamecharacter", "/api/characters/rename"),
    ("/editcharacter", "/api/characters/edit"),
    ("/editcharacterattribute", "/api/characters/edit-attribute"),
    ("/v2/editcharacterattribute", "/api/characters/merge-attributes"),
    ("/deletecharacter", "/api/characters/delete"),
    ("/getcharacters", "/api/characters/all"),
    ("/getonecharacter", "/api/characters/get"),
    ("/getallchatsofcharacter", "/api/characters/chats"),
    ("/importcharacter", "/api/characters/import"),
    ("/dupecharacter", "/api/characters/duplicate"),
    ("/exportcharacter", "/api/characters/export"),
    ("/savechat", "/api/chats/save"),
    ("/getchat", "/api/chats/get"),
    ("/renamechat", "/api/chats/rename"),
    ("/delchat", "/api/chats/delete"),
    ("/exportchat", "/api/chats/export"),
    ("/importgroupchat", "/api/chats/group/import"),
    ("/importchat", "/api/chats/import"),
    ("/getgroupchat", "/api/chats/group/get"),
    ("/deletegroupchat", "/api/chats/group/delete"),
    ("/savegroupchat", "/api/chats/group/save"),
    ("/getgroups", "/api/groups/all"),
    ("/creategroup", "/api/groups/create"),
    ("/editgroup", "/api/groups/edit"),
    ("/deletegroup", "/api/groups/delete"),
    ("/getworldinfo", "/api/worldinfo/get"),
    ("/deleteworldinfo", "/api/worldinfo/delete"),
    ("/importworldinfo", "/api/worldinfo/import"),
    ("/editworldinfo", "/api/worldinfo/edit"),
    ("/getstats", "/api/stats/get"),
    ("/recreatestats", "/api/stats/recreate"),
    ("/updatestats", "/api/stats/update"),
    ("/getbackgrounds", "/api/backgrounds/all"),
    ("/delbackground", "/api/backgrounds/delete"),
    ("/renamebackground", "/api/backgrounds/rename"),
    ("/downloadbackground", "/api/backgrounds/upload"),
    ("/savetheme", "/api/themes/save"),
    ("/getuseravatars", "/api/avatars/get"),
    ("/deleteuseravatar", "/api/avatars/delete"),
    ("/uploaduseravatar", "/api/avatars/upload"),
    ("/deletequickreply", "/api/quick-replies/delete"),
    ("/savequickreply", "/api/quick-replies/save"),
    ("/uploadimage", "/api/images/upload"),
    ("/listimgfiles/{folder}", "/api/images/list/:folder"),
    ("/api/content/import", "/api/content/importURL"),
    ("/savemovingui", "/api/moving-ui/save"),
    ("/api/serpapi/search", "/api/search/serpapi"),
    ("/api/serpapi/visit", "/api/search/visit"),
    ("/api/serpapi/transcript", "/api/search/transcript"),
];

pub fn legacy_redirects_router() -> Router<AppState> {
    redirect_routes()
}

fn redirect_routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    REDIRECTS.into_iter().fold(Router::new(), |router, (src, dst)| {
        let redirect = any(move || async move { Redirect::permanent(dst) });
        router.route(src, redirect.clone())
            .route(&format!("{src}/"), redirect.clone())
            .route(&format!("{src}/{{*rest}}"), redirect)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::{Request, StatusCode, header}};
    use tower::ServiceExt;

    #[tokio::test]
    async fn all_prefix_mounts_preserve_method_and_use_literal_locations() {
        let router = redirect_routes::<()>();
        for (src, dst) in REDIRECTS {
            for tail in ["", "/", "/ignored?query=1"] {
                let uri = format!("{}{tail}", src.replace("{folder}", "test-folder"));
                let req = Request::post(uri).body(Body::empty()).unwrap();
                let res = router.clone().oneshot(req).await.unwrap();
                assert_eq!(res.status(), StatusCode::PERMANENT_REDIRECT);
                assert_eq!(res.headers()[header::LOCATION], dst);
            }
        }
    }
}
