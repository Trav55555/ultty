//! Deferred native image quad geometry builder.

use crate::renderer::{DeferredImageRender, Vertex};

pub(super) fn native_image_quad(image: &DeferredImageRender) -> ([Vertex; 4], [u32; 6]) {
    let color = [1.0f32, 1.0, 1.0, 1.0];
    let vertices = [
        Vertex {
            position: [image.x, image.y],
            tex_coord: [0.0, 0.0],
            color,
            is_color: 0,
        },
        Vertex {
            position: [image.x + image.w, image.y],
            tex_coord: [1.0, 0.0],
            color,
            is_color: 0,
        },
        Vertex {
            position: [image.x + image.w, image.y + image.h],
            tex_coord: [1.0, 1.0],
            color,
            is_color: 0,
        },
        Vertex {
            position: [image.x, image.y + image.h],
            tex_coord: [0.0, 1.0],
            color,
            is_color: 0,
        },
    ];
    let indices = [0, 1, 2, 0, 2, 3];

    (vertices, indices)
}

#[cfg(test)]
mod tests {
    use ultty_protocol::RegionId;

    use super::native_image_quad;
    use crate::renderer::DeferredImageRender;

    #[test]
    fn native_image_quad_preserves_geometry_and_indices() {
        let image = DeferredImageRender {
            resource: (1, RegionId::new(7)),
            x: 10.0,
            y: 20.0,
            w: 30.0,
            h: 40.0,
        };

        let (vertices, indices) = native_image_quad(&image);

        assert_eq!(vertices[0].position, [10.0, 20.0]);
        assert_eq!(vertices[1].position, [40.0, 20.0]);
        assert_eq!(vertices[2].position, [40.0, 60.0]);
        assert_eq!(vertices[3].position, [10.0, 60.0]);
        assert_eq!(indices, [0, 1, 2, 0, 2, 3]);
    }
}
